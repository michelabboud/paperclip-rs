//! Skill test reads (W3-35): templates list (built-in
//! prepended), inputs list, runs list, run detail over
//! migrations 0080/0081. No migration; GETs never mutate,
//! expire, or execute anything.
//!
//! Recorded adaptations (plan addendum): no
//! `harness_project_id` column exists (W3-34 Q9) — the run's
//! project is derived from the live harness issue row, which
//! survives every soft path; reads reuse W3-33 typed list ops.

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::{SkillTestRunRow, StoreError};
use paperclip_domain::redaction::redact_value;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_skill_test_fixtures::{built_in_template, input_json, template_json};
use crate::services::skill_access::{assert_skill_visible, readable_project_ids};

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/skill-test-run-templates",
            get(list_templates),
        )
        .route(
            "/api/companies/{cid}/skills/{skill_id}/test-inputs",
            get(list_inputs),
        )
        .route(
            "/api/companies/{cid}/skills/{skill_id}/test-runs",
            get(list_runs),
        )
        .route(
            "/api/companies/{cid}/skills/{skill_id}/test-runs/{run_id}",
            get(get_run),
        )
}

// -- gates ---------------------------------------------------------------------

async fn company_gate(state: &AppState, actor: &Actor, raw: &str) -> Result<Uuid, ApiError> {
    let cid = Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))?;
    actor.require_company(cid)?;
    match state.store.get_company(cid).await {
        Ok(_) => Ok(cid),
        Err(StoreError::NotFound(_)) => Err(ApiError::not_found("resource not found")),
        Err(other) => Err(other.into()),
    }
}

async fn skill_gate(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    raw: &str,
) -> Result<(Value, Uuid), ApiError> {
    let sid = Uuid::parse_str(raw).map_err(|_| ApiError::not_found("Skill not found"))?;
    let row = match state.store.get_company_skill(cid, sid).await {
        Ok(row) => row,
        Err(StoreError::NotFound(_)) => return Err(ApiError::not_found("Skill not found")),
        Err(other) => return Err(other.into()),
    };
    assert_skill_visible(&state.store, Some(actor), cid, &row).await?;
    Ok((row, sid))
}

fn run_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "Test run not found" })),
    )
        .into_response()
}

// -- projections ---------------------------------------------------------------

fn normalize_status(raw: &str) -> &'static str {
    match raw {
        "running" => "running",
        "succeeded" => "succeeded",
        "failed" => "failed",
        "cancelled" => "cancelled",
        _ => "queued",
    }
}

/// Safe agent descriptor for read views (plan hardening):
/// identity + model only; raw configuration never travels.
fn safe_agent_descriptor(raw: &str) -> Value {
    let parsed = serde_json::from_str::<Value>(raw)
        .ok()
        .filter(|value| value.is_object());
    let Some(obj) = parsed else {
        return json!({});
    };
    let string_or_null = |key: &str| {
        obj.get(key)
            .filter(|value| value.is_string())
            .cloned()
            .unwrap_or(Value::Null)
    };
    redact_value(&json!({
        "agentId": string_or_null("agentId"),
        "name": string_or_null("name"),
        "role": string_or_null("role"),
        "adapterType": string_or_null("adapterType"),
        "model": string_or_null("model"),
        "adapterConfig": Value::Null,
        "runtimeConfig": Value::Null,
        "assignedSkills": Value::Null,
        "instructionsRef": Value::Null,
    }))
}

fn run_read_json(row: &SkillTestRunRow, cost: Option<Value>) -> Value {
    let description = if row.harness_issue_description.is_empty() {
        row.input_snapshot.clone()
    } else {
        row.harness_issue_description.clone()
    };
    let output_key = if row.output_document_key.is_empty() {
        "output".to_owned()
    } else {
        row.output_document_key.clone()
    };
    json!({
        "id": row.id,
        "companyId": row.company_id,
        "skillId": row.skill_id,
        "inputId": row.input_id,
        "inputSnapshot": row.input_snapshot,
        "skillVersionId": row.skill_version_id,
        "agentId": row.agent_id,
        "agentConfigSnapshot": safe_agent_descriptor(&row.agent_config_snapshot),
        "issueId": row.issue_id,
        "templateId": row.template_id,
        "templateName": row.template_name,
        "templateBody": row.template_body,
        "renderedTemplateBody": row.rendered_template_body,
        "harnessIssueDescription": description,
        "status": normalize_status(&row.status),
        "outputDocumentKey": output_key,
        "outputSnapshot": row.output_snapshot,
        "error": row.error,
        "deletedAt": row.deleted_at,
        "supersededAt": row.superseded_at,
        "harnessIssueExpiresAt": row.harness_issue_expires_at,
        "harnessIssueDeletedAt": row.harness_issue_deleted_at,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
        "cost": cost.unwrap_or_else(|| json!({
            "costCents": 0,
            "inputTokens": 0,
            "cachedInputTokens": 0,
            "outputTokens": 0,
        })),
        "taskExpired": row.harness_issue_deleted_at.is_some(),
    })
}

fn inventory_projection(version: &Value) -> Value {
    let project = |entries: &[Value], require_kind: bool| -> Value {
        let mut out = Vec::new();
        for entry in entries {
            let Some(path) = entry.get("path").and_then(Value::as_str) else {
                continue;
            };
            let kind = entry.get("kind").and_then(Value::as_str);
            let kind = match kind {
                Some(kind) => kind.to_owned(),
                None if require_kind => continue,
                None if path == "SKILL.md" => "skill".to_owned(),
                None => "file".to_owned(),
            };
            out.push(json!({ "path": path, "kind": kind }));
        }
        Value::Array(out)
    };
    if let Some(map) = version
        .get("packageFileMap")
        .filter(|value| value.is_array())
    {
        return project(map.as_array().expect("array checked"), true);
    }
    match version.get("fileInventory") {
        Some(Value::Array(entries)) => project(entries, false),
        _ => json!([]),
    }
}

fn version_projection(version: &Value) -> Value {
    json!({
        "id": version.get("id").cloned().unwrap_or(Value::Null),
        "companyId": version.get("companyId").cloned().unwrap_or(Value::Null),
        "companySkillId": version.get("companySkillId").cloned().unwrap_or(Value::Null),
        "repositorySnapshotId": version.get("repositorySnapshotId").cloned().unwrap_or(Value::Null),
        "repositorySkillPath": version.get("repositorySkillPath").cloned().unwrap_or(Value::Null),
        "revisionNumber": version.get("revisionNumber").cloned().unwrap_or(Value::Null),
        "label": version.get("label").cloned().unwrap_or(Value::Null),
        "releaseId": version.get("releaseId").cloned().unwrap_or(Value::Null),
        "releaseName": version.get("releaseName").cloned().unwrap_or(Value::Null),
        "releasedAt": version.get("releasedAt").cloned().unwrap_or(Value::Null),
        "fileInventory": inventory_projection(version),
        "authorAgentId": version.get("authorAgentId").cloned().unwrap_or(Value::Null),
        "authorUserId": version.get("authorUserId").cloned().unwrap_or(Value::Null),
        "createdAt": version.get("createdAt").cloned().unwrap_or(Value::Null),
    })
}

fn stamp_lte(left: &str, right: &str) -> bool {
    match (
        OffsetDateTime::parse(left, &Rfc3339),
        OffsetDateTime::parse(right, &Rfc3339),
    ) {
        (Ok(a), Ok(b)) => a <= b,
        _ => left <= right,
    }
}

/// Load harness issues for runs and keep only runs whose
/// pinned project (derived from the live issue) is readable.
/// Returns (row, harness issue projection) pairs.
pub(crate) async fn visible_runs(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    runs: Vec<SkillTestRunRow>,
) -> Result<Vec<(SkillTestRunRow, Option<Value>)>, ApiError> {
    let mut with_issues: Vec<(SkillTestRunRow, Option<Value>)> = Vec::with_capacity(runs.len());
    let mut project_ids: Vec<Uuid> = Vec::new();
    for row in runs {
        let issue = state
            .store
            .get_skill_test_harness_issue(cid, row.issue_id)
            .await?;
        if let Some(pid) = issue
            .as_ref()
            .and_then(|issue| issue.get("projectId"))
            .and_then(Value::as_str)
            .and_then(|text| Uuid::parse_str(text).ok())
        {
            project_ids.push(pid);
        }
        with_issues.push((row, issue));
    }
    let readable = readable_project_ids(&state.store, actor, cid, &project_ids).await?;
    let kept = with_issues
        .into_iter()
        .filter(|(_, issue)| {
            let pid = issue
                .as_ref()
                .and_then(|issue| issue.get("projectId"))
                .and_then(Value::as_str)
                .and_then(|text| Uuid::parse_str(text).ok());
            match pid {
                None => true,
                Some(pid) => readable.contains(&pid),
            }
        })
        .collect();
    Ok(kept)
}

// -- handlers ------------------------------------------------------------------

async fn list_templates(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid_raw): Path<String>,
) -> Result<Response, ApiError> {
    let cid = company_gate(&state, &actor, &cid_raw).await?;
    let rows = state.store.list_skill_test_run_templates(cid).await?;
    let mut out = vec![built_in_template(cid)];
    out.extend(rows.iter().map(template_json));
    Ok(Json(Value::Array(out)).into_response())
}

async fn list_inputs(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid_raw, skill_raw)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let cid = company_gate(&state, &actor, &cid_raw).await?;
    let (_skill, skill_id) = skill_gate(&state, &actor, cid, &skill_raw).await?;
    let rows = state.store.list_skill_test_inputs(cid, skill_id).await?;
    let out = rows.iter().map(input_json).collect::<Vec<_>>();
    Ok(Json(Value::Array(out)).into_response())
}

async fn list_runs(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid_raw, skill_raw)): Path<(String, String)>,
    query: Result<Query<Vec<(String, String)>>, QueryRejection>,
) -> Result<Response, ApiError> {
    let cid = company_gate(&state, &actor, &cid_raw).await?;
    let (_skill, skill_id) = skill_gate(&state, &actor, cid, &skill_raw).await?;
    let pairs = match query {
        Ok(Query(pairs)) => pairs,
        Err(_) => {
            return Ok((
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "inputId must be a UUID" })),
            )
                .into_response());
        }
    };
    let input_id = match pairs.iter().find(|(key, _)| key == "inputId") {
        None => None,
        Some((_, value)) => match Uuid::parse_str(value) {
            Ok(id) => Some(id),
            Err(_) => {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "inputId must be a UUID" })),
                )
                    .into_response());
            }
        },
    };
    let runs = state
        .store
        .list_skill_test_runs(cid, skill_id, input_id)
        .await?;
    let visible = visible_runs(&state, &actor, cid, runs).await?;
    let issue_ids: Vec<Uuid> = visible.iter().map(|(row, _)| row.issue_id).collect();
    let costs = state.store.skill_test_run_costs(cid, &issue_ids).await?;
    let out = visible
        .iter()
        .map(|(row, _)| run_read_json(row, costs.get(&row.issue_id).cloned()))
        .collect::<Vec<_>>();
    Ok(Json(Value::Array(out)).into_response())
}

async fn get_run(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid_raw, skill_raw, run_raw)): Path<(String, String, String)>,
) -> Result<Response, ApiError> {
    let cid = company_gate(&state, &actor, &cid_raw).await?;
    let (_skill, skill_id) = skill_gate(&state, &actor, cid, &skill_raw).await?;
    let run_id = match Uuid::parse_str(&run_raw) {
        Ok(id) => id,
        Err(_) => return Ok(run_not_found()),
    };
    let Some(run) = state
        .store
        .get_skill_test_run_for_skill(cid, skill_id, run_id)
        .await?
    else {
        return Ok(run_not_found());
    };
    let visible = visible_runs(&state, &actor, cid, vec![run]).await?;
    let Some((run, harness_issue)) = visible.into_iter().next() else {
        return Ok(run_not_found());
    };
    let version = match state
        .store
        .get_skill_version(cid, skill_id, run.skill_version_id)
        .await
    {
        Ok(version) => version,
        Err(StoreError::NotFound(_)) => {
            return Err(ApiError::not_found("Skill version not found"));
        }
        Err(other) => return Err(other.into()),
    };
    let costs = state
        .store
        .skill_test_run_costs(cid, &[run.issue_id])
        .await?;
    let mut body = run_read_json(&run, costs.get(&run.issue_id).cloned());
    body["skillVersion"] = version_projection(&version);
    body["outputBody"] = json!(run.output_snapshot);
    // The run belongs to the skill; the task's own content belongs to the
    // task's readers.
    let scope = crate::services::authorization::require_read_scope(&actor)?;
    let task_readable = !state
        .store
        .readable_issue_ids(
            cid,
            &scope,
            &std::collections::BTreeSet::from([run.issue_id]),
        )
        .await?
        .is_empty();
    let (content, issue_projection, documents, interactions) =
        harness_content(&state, cid, &run, harness_issue.filter(|_| task_readable)).await?;
    body["harnessIssue"] = issue_projection;
    body["documents"] = json!(
        documents
            .iter()
            .map(|doc| json!({
                "key": doc.get("key").cloned().unwrap_or(Value::Null),
                "title": doc.get("title").cloned().unwrap_or(Value::Null),
                "updatedAt": doc.get("updatedAt").cloned().unwrap_or(Value::Null),
                "body": doc.get("body").cloned().unwrap_or(Value::Null),
            }))
            .collect::<Vec<_>>()
    );
    body["harnessContent"] = content;
    body["interactions"] = json!(interactions);
    body["artifacts"] = json!([]);
    Ok(Json(body).into_response())
}

/// Harness content block: when the run is marked deleted, skip
/// all live reads (`expired` vs `deleted` by stamp order);
/// a missing issue reads `missing`; otherwise live documents
/// and interactions load. Returns (content, issue projection,
/// documents, interactions).
async fn harness_content(
    state: &AppState,
    cid: Uuid,
    run: &SkillTestRunRow,
    harness_issue: Option<Value>,
) -> Result<(Value, Value, Vec<Value>, Vec<Value>), ApiError> {
    let empty_content = |available: bool, reason: Option<&str>| {
        json!({
            "available": available,
            "unavailableReason": reason,
            "documents": [],
            "attachments": [],
            "workProducts": [],
        })
    };
    if let Some(deleted_at) = &run.harness_issue_deleted_at {
        let reason = match &run.harness_issue_expires_at {
            Some(expires) if stamp_lte(expires, deleted_at) => "expired",
            _ => "deleted",
        };
        return Ok((
            empty_content(false, Some(reason)),
            Value::Null,
            vec![],
            vec![],
        ));
    }
    let Some(issue) = harness_issue else {
        return Ok((
            empty_content(false, Some("missing")),
            Value::Null,
            vec![],
            vec![],
        ));
    };
    let documents = state
        .store
        .list_skill_test_harness_documents(cid, run.issue_id)
        .await?;
    let interactions = state
        .store
        .list_skill_test_harness_interactions(cid, run.issue_id)
        .await?;
    let issue_projection = json!({
        "id": issue.get("id").cloned().unwrap_or(Value::Null),
        "identifier": issue.get("identifier").cloned().unwrap_or(Value::Null),
        "title": issue.get("title").cloned().unwrap_or(Value::Null),
        "status": issue.get("status").cloned().unwrap_or(Value::Null),
        "hiddenAt": issue.get("hiddenAt").cloned().unwrap_or(Value::Null),
    });
    let content = json!({
        "available": true,
        "unavailableReason": Value::Null,
        "documents": documents,
        "attachments": [],
        "workProducts": [],
    });
    Ok((content, issue_projection, documents, interactions))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use paperclip_db::{NewSkillTestRun, NewSkillTestRunTemplate, SkillTestRunRow, Store};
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
            "paperclip-skill-reads-test-{}-{}",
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

    fn request(method: Method, uri: &str, board: bool) -> Request<Body> {
        let builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost");
        let mut req = builder.body(Body::empty()).expect("request");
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

    async fn seed_skill(state: &AppState, cid: Uuid) -> Uuid {
        let id = Uuid::now_v7();
        let full = id.simple().to_string();
        let suffix = full[full.len() - 8..].to_owned();
        sqlx::query(
            "INSERT INTO company_skills (id, company_id, key, slug, name, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'Demo Skill', ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(format!("demo-{suffix}"))
        .bind(format!("demo-skill-{suffix}"))
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed skill");
        id
    }

    async fn seed_agent(state: &AppState, cid: Uuid) -> Uuid {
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
        agent.id
    }

    async fn seed_version(
        state: &AppState,
        cid: Uuid,
        skill: Uuid,
        inventory: &str,
        package_map: Option<&str>,
    ) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO company_skill_versions \
             (id, company_id, company_skill_id, revision_number, file_inventory_json, \
              package_file_map, created_at) \
             VALUES (?, ?, ?, \
              (SELECT COALESCE(MAX(revision_number), 0) + 1 FROM company_skill_versions \
               WHERE company_skill_id = ?), ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(skill.to_string())
        .bind(skill.to_string())
        .bind(inventory)
        .bind(package_map)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed version");
        sqlx::query("UPDATE company_skills SET current_version_id = ? WHERE id = ?")
            .bind(id.to_string())
            .bind(skill.to_string())
            .execute(state.store.pool())
            .await
            .expect("point current version");
        id
    }

    async fn seed_run(
        state: &AppState,
        cid: Uuid,
        skill: Uuid,
        agent: Uuid,
        version: Uuid,
        input_id: Option<Uuid>,
        snapshot: &str,
    ) -> SkillTestRunRow {
        state
            .store
            .create_skill_test_run(
                cid,
                skill,
                &NewSkillTestRun {
                    id: Uuid::now_v7(),
                    issue_id: Uuid::now_v7(),
                    input_id,
                    input_snapshot: snapshot.to_owned(),
                    skill_version_id: version,
                    agent_id: agent,
                    agent_config_snapshot: "{}".to_owned(),
                    template_id: None,
                    template_name: None,
                    template_body: None,
                    rendered_template_body: None,
                    harness_issue_description: snapshot.to_owned(),
                    issue_title: "Skill test: Demo Skill".to_owned(),
                    project_id: None,
                    visibility: None,
                    created_by_user_id: Some("user-1".to_owned()),
                    retention_days: 7,
                },
            )
            .await
            .expect("seed run")
    }

    fn templates_uri(cid: Uuid) -> String {
        format!("/api/companies/{cid}/skill-test-run-templates")
    }

    fn inputs_uri(cid: Uuid, skill: Uuid) -> String {
        format!("/api/companies/{cid}/skills/{skill}/test-inputs")
    }

    fn runs_uri(cid: Uuid, skill: Uuid) -> String {
        format!("/api/companies/{cid}/skills/{skill}/test-runs")
    }

    #[tokio::test]
    async fn templates_prepend_builtin_and_filter_deleted() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "TA").await;
        let other = seed_company(&state, "TB").await;
        let mk = |name: &str| NewSkillTestRunTemplate {
            name: name.to_owned(),
            description: None,
            body: "body".to_owned(),
            created_by_agent_id: None,
            created_by_user_id: Some("user-1".to_owned()),
            updated_by_agent_id: None,
            updated_by_user_id: Some("user-1".to_owned()),
        };
        let live_b = state
            .store
            .create_skill_test_run_template(cid, &mk("b-name"))
            .await
            .expect("tpl b");
        let _live_a = state
            .store
            .create_skill_test_run_template(cid, &mk("a-name"))
            .await
            .expect("tpl a");
        let dead = state
            .store
            .create_skill_test_run_template(cid, &mk("dead"))
            .await
            .expect("tpl dead");
        state
            .store
            .soft_delete_skill_test_run_template(cid, dead.id)
            .await
            .expect("delete tpl");
        let _foreign = state
            .store
            .create_skill_test_run_template(other, &mk("foreign"))
            .await
            .expect("tpl foreign");
        let (status, body) = send(
            router.clone(),
            request(Method::GET, &templates_uri(cid), true),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let arr = body.as_array().expect("bare array");
        assert_eq!(arr.len(), 3, "builtin + 2 live: {body}");
        assert_eq!(arr[0]["id"], json!("built-in:default-test-template"));
        assert_eq!(arr[0]["builtIn"], json!(true));
        assert_eq!(arr[0]["createdAt"], json!("2026-01-01T00:00:00.000Z"));
        assert_eq!(arr[1]["name"], json!("a-name"), "sorted by name");
        assert_eq!(arr[1]["builtIn"], json!(false));
        assert_eq!(arr[1]["description"], Value::Null);
        assert_eq!(arr[2]["id"], json!(live_b.id));
    }

    #[tokio::test]
    async fn inputs_are_scoped_to_company_and_skill() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "IA").await;
        let other = seed_company(&state, "IB").await;
        let skill = seed_skill(&state, cid).await;
        let other_skill = seed_skill(&state, cid).await;
        let foreign_skill = seed_skill(&state, other).await;
        let kept = state
            .store
            .create_skill_test_input(cid, skill, "b-in", "cb", None)
            .await
            .expect("in b");
        let _first = state
            .store
            .create_skill_test_input(cid, skill, "a-in", "ca", None)
            .await
            .expect("in a");
        let dead = state
            .store
            .create_skill_test_input(cid, skill, "dead", "cd", None)
            .await
            .expect("in dead");
        state
            .store
            .soft_delete_skill_test_input(cid, skill, dead.id)
            .await
            .expect("delete");
        let _ = state
            .store
            .create_skill_test_input(cid, other_skill, "other-skill", "x", None)
            .await
            .expect("in other skill");
        let _ = state
            .store
            .create_skill_test_input(other, foreign_skill, "foreign", "x", None)
            .await
            .expect("in foreign");
        let (status, body) = send(
            router.clone(),
            request(Method::GET, &inputs_uri(cid, skill), true),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let arr = body.as_array().expect("array");
        assert_eq!(arr.len(), 2, "{body}");
        assert_eq!(arr[0]["name"], json!("a-in"));
        assert_eq!(arr[1]["id"], json!(kept.id));
        assert_eq!(arr[1]["createdBy"], Value::Null);
    }

    #[tokio::test]
    async fn runs_filter_input_and_keep_superseded() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "RA").await;
        let skill = seed_skill(&state, cid).await;
        let agent = seed_agent(&state, cid).await;
        let version = seed_version(&state, cid, skill, "[]", None).await;
        let in1 = state
            .store
            .create_skill_test_input(cid, skill, "in-1", "c1", None)
            .await
            .expect("in1");
        let in2 = state
            .store
            .create_skill_test_input(cid, skill, "in-2", "c2", None)
            .await
            .expect("in2");
        let adhoc = seed_run(&state, cid, skill, agent, version, None, "adhoc").await;
        let r_in1 = seed_run(&state, cid, skill, agent, version, Some(in1.id), "one").await;
        let r_in2 = seed_run(&state, cid, skill, agent, version, Some(in2.id), "two").await;
        let _r_in1_new =
            seed_run(&state, cid, skill, agent, version, Some(in1.id), "one-new").await;
        // r_in2 then soft-deleted: gone from every list.
        state
            .store
            .soft_delete_skill_test_run(cid, skill, r_in2.id)
            .await
            .expect("delete r_in2");
        let _ = adhoc;
        let uri = runs_uri(cid, skill);
        let (status, all) = send(router.clone(), request(Method::GET, &uri, true)).await;
        assert_eq!(status, StatusCode::OK, "{all}");
        let ids: Vec<&Value> = all
            .as_array()
            .expect("array")
            .iter()
            .map(|r| &r["id"])
            .collect();
        assert_eq!(ids.len(), 3, "adhoc + in1 superseded + in1-new: {all}");
        let (status, filtered) = send(
            router.clone(),
            request(Method::GET, &format!("{uri}?inputId={}", in1.id), true),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{filtered}");
        let farr = filtered.as_array().expect("array");
        assert_eq!(
            farr.len(),
            2,
            "both in1 runs kept incl superseded: {filtered}"
        );
        assert!(farr.iter().any(|r| r["id"] == json!(r_in1.id)));
        assert_eq!(farr[0]["supersededAt"], Value::Null, "newest first");
        assert!(farr[1]["supersededAt"].is_string(), "superseded kept");
        // Deleted run's input filter yields [].
        let (status, gone) = send(
            router.clone(),
            request(Method::GET, &format!("{uri}?inputId={}", in2.id), true),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{gone}");
        assert_eq!(gone, json!([]));
        // Invalid inputId -> 400 exact message.
        let (status, body) = send(
            router.clone(),
            request(Method::GET, &format!("{uri}?inputId=nope"), true),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], json!("inputId must be a UUID"));
    }

    #[tokio::test]
    async fn skill_test_reads_bad_ids_are_masked() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "BI").await;
        let skill = seed_skill(&state, cid).await;
        // Malformed company -> 404 resource not found.
        let (status, body) = send(
            router.clone(),
            request(
                Method::GET,
                "/api/companies/nope/skill-test-run-templates",
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("resource not found"));
        // Unknown company -> same mask.
        let (status, body) = send(
            router.clone(),
            request(Method::GET, &templates_uri(Uuid::now_v7()), true),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("resource not found"));
        // Malformed skill -> 404 Skill not found.
        let bad_skill = format!("/api/companies/{cid}/skills/nope/test-inputs");
        let (status, body) = send(router.clone(), request(Method::GET, &bad_skill, true)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Skill not found"));
        // Unknown skill -> same.
        let (status, body) = send(
            router.clone(),
            request(Method::GET, &inputs_uri(cid, Uuid::now_v7()), true),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Skill not found"));
        // Malformed run id -> 404 Test run not found.
        let bad_run = format!("{}/nope", runs_uri(cid, skill));
        let (status, body) = send(router.clone(), request(Method::GET, &bad_run, true)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Test run not found"));
    }

    fn session_board(user_id: Uuid, memberships: Vec<Uuid>, instance_admin: bool) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin,
            memberships,
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    async fn member_actor(state: &AppState, cid: Uuid, role: &str, admin: bool) -> Actor {
        let user = state
            .store
            .create_user(role, &format!("{role}-{}@x.io", Uuid::new_v4()), None)
            .await
            .expect("user");
        state
            .store
            .ensure_membership(cid, "user", &user.id.to_string(), Some(role))
            .await
            .expect("membership");
        session_board(user.id, vec![cid], admin)
    }

    fn agent_actor(company_id: Uuid) -> Actor {
        Actor::Agent {
            agent_id: Uuid::now_v7(),
            company_id,
            responsible_user_id: String::new(),
            run_id: None,
            relayed_human_user_id: None,
        }
    }

    #[tokio::test]
    async fn skill_test_reads_apply_caller_rights() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "CR").await;
        let other = seed_company(&state, "CS").await;
        let skill = seed_skill(&state, cid).await;
        // Signed out -> 401 authentication required.
        let (status, body) = send(
            router.clone(),
            request(Method::GET, &templates_uri(cid), false),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], json!("authentication required"));
        // Agent of another company -> masked 404.
        let err = list_templates(
            State(state.clone()),
            agent_actor(other),
            Path(cid.to_string()),
        )
        .await
        .expect_err("foreign agent denied");
        assert!(
            matches!(&err, ApiError::NotFound(msg) if msg == "resource not found"),
            "{err:?}"
        );
        // Agent of this company -> allowed.
        let ok = list_templates(
            State(state.clone()),
            agent_actor(cid),
            Path(cid.to_string()),
        )
        .await
        .expect("same-company agent allowed");
        assert_eq!(ok.status(), StatusCode::OK);
        // Viewer, member, administrator session boards -> allowed.
        for (role, admin) in [("viewer", false), ("member", false), ("admin", true)] {
            let actor = member_actor(&state, cid, role, admin).await;
            let resp = list_templates(State(state.clone()), actor.clone(), Path(cid.to_string()))
                .await
                .unwrap_or_else(|err| panic!("{role} templates: {err:?}"));
            assert_eq!(resp.status(), StatusCode::OK, "{role}");
            let resp = list_inputs(
                State(state.clone()),
                actor,
                Path((cid.to_string(), skill.to_string())),
            )
            .await
            .unwrap_or_else(|err| panic!("{role} inputs: {err:?}"));
            assert_eq!(resp.status(), StatusCode::OK, "{role}");
        }
    }

    async fn seed_document(
        state: &AppState,
        cid: Uuid,
        issue: Uuid,
        key: &str,
        body: &str,
    ) -> Uuid {
        let doc = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO documents (id, company_id, title, format, latest_body, \
             latest_revision_number, created_at, updated_at) \
             VALUES (?, ?, NULL, 'markdown', ?, 1, ?, ?)",
        )
        .bind(doc.to_string())
        .bind(cid.to_string())
        .bind(body)
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed document");
        sqlx::query(
            "INSERT INTO issue_documents (id, company_id, issue_id, document_id, key, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(issue.to_string())
        .bind(doc.to_string())
        .bind(key)
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("link document");
        doc
    }

    async fn seed_interaction(state: &AppState, cid: Uuid, issue: Uuid) {
        sqlx::query(
            "INSERT INTO issue_thread_interactions \
             (id, company_id, issue_id, kind, status, title, payload, created_at, updated_at) \
             VALUES (?, ?, ?, 'approval', 'pending', NULL, '{}', ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(issue.to_string())
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed interaction");
    }

    #[tokio::test]
    async fn run_detail_only_loads_its_stored_harness() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "DH").await;
        let other = seed_company(&state, "DI").await;
        let skill = seed_skill(&state, cid).await;
        let agent = seed_agent(&state, cid).await;
        let version = seed_version(
            &state,
            cid,
            skill,
            "[{\"path\":\"SKILL.md\",\"content\":\"# x\"}]",
            None,
        )
        .await;
        let run = seed_run(&state, cid, skill, agent, version, None, "snap").await;
        let _doc = seed_document(&state, cid, run.issue_id, "output", "hello doc").await;
        seed_interaction(&state, cid, run.issue_id).await;
        // Foreign-company document linked to the same issue: excluded.
        let _foreign_doc = seed_document(&state, other, run.issue_id, "foreign", "nope").await;
        let uri = format!("{}/{}", runs_uri(cid, skill), run.id);
        let (status, body) = send(router.clone(), request(Method::GET, &uri, true)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["outputBody"], json!(""));
        assert_eq!(body["harnessIssue"]["id"], json!(run.issue_id));
        assert_eq!(body["skillVersion"]["id"], json!(version));
        assert_eq!(
            body["skillVersion"]["fileInventory"],
            json!([{ "path": "SKILL.md", "kind": "skill" }])
        );
        assert_eq!(body["harnessContent"]["available"], json!(true));
        assert_eq!(body["harnessContent"]["unavailableReason"], Value::Null);
        let docs = body["harnessContent"]["documents"]
            .as_array()
            .expect("docs");
        assert_eq!(docs.len(), 1, "foreign doc excluded: {body}");
        assert_eq!(docs[0]["key"], json!("output"));
        assert_eq!(docs[0]["body"], json!("hello doc"));
        assert_eq!(body["documents"][0]["body"], json!("hello doc"));
        assert_eq!(body["documents"][0]["key"], json!("output"));
        assert_eq!(
            body["interactions"][0]["title"],
            json!("approval"),
            "kind fallback"
        );
        assert_eq!(body["artifacts"], json!([]));
        // Wrong skill -> 404 Test run not found.
        let other_skill = seed_skill(&state, cid).await;
        let wrong = format!("{}/{}", runs_uri(cid, other_skill), run.id);
        let (status, body) = send(router.clone(), request(Method::GET, &wrong, true)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Test run not found"));
        // Version from another skill -> 404 Skill version not found.
        let other_version = seed_version(&state, cid, other_skill, "[]", None).await;
        sqlx::query("UPDATE company_skill_test_runs SET skill_version_id = ? WHERE id = ?")
            .bind(other_version.to_string())
            .bind(run.id.to_string())
            .execute(state.store.pool())
            .await
            .expect("repoint version");
        let (status, body) = send(router.clone(), request(Method::GET, &uri, true)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Skill version not found"));
        // packageFileMap precedence over stored inventory.
        let mapped_version = seed_version(
            &state,
            cid,
            skill,
            "[{\"path\":\"SKILL.md\",\"content\":\"# x\"}]",
            Some("[{\"path\":\"p.md\",\"kind\":\"pkg\"},{\"path\":\"q.md\"}]"),
        )
        .await;
        sqlx::query("UPDATE company_skill_test_runs SET skill_version_id = ? WHERE id = ?")
            .bind(mapped_version.to_string())
            .bind(run.id.to_string())
            .execute(state.store.pool())
            .await
            .expect("repoint mapped version");
        let (status, body) = send(router.clone(), request(Method::GET, &uri, true)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["skillVersion"]["fileInventory"],
            json!([{ "path": "p.md", "kind": "pkg" }]),
            "map wins; kindless entry dropped: {body}"
        );
    }

    #[tokio::test]
    async fn test_run_detail_has_cost_and_safe_agent_descriptor() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "CD").await;
        let other = seed_company(&state, "CE").await;
        let skill = seed_skill(&state, cid).await;
        let agent = seed_agent(&state, cid).await;
        let version = seed_version(&state, cid, skill, "[]", None).await;
        let run = seed_run(&state, cid, skill, agent, version, None, "snap").await;
        sqlx::query("UPDATE company_skill_test_runs SET agent_config_snapshot = ? WHERE id = ?")
            .bind(
                json!({
                    "agentId": agent,
                    "name": "Agent A",
                    "role": "engineer",
                    "adapterType": "process",
                    "model": "gpt-x",
                    "adapterConfig": { "apiKey": "SECRET-KEY" },
                    "runtimeConfig": { "token": "SECRET-TOK" },
                    "assignedSkills": { "x": 1 },
                    "instructionsRef": "/etc/private/instructions.md",
                })
                .to_string(),
            )
            .bind(run.id.to_string())
            .execute(state.store.pool())
            .await
            .expect("seed snapshot");
        for (company, key) in [(cid, "cost-a"), (other, "cost-b")] {
            sqlx::query(
                "INSERT INTO cost_events \
                 (id, company_id, agent_id, issue_id, idempotency_key, provider, model, \
                  input_tokens, cached_input_tokens, output_tokens, amount_sub_cents, \
                  occurred_at, created_at) \
                 VALUES (?, ?, ?, ?, ?, 'test', 'm', 10, 2, 5, 25000000, ?, ?)",
            )
            .bind(Uuid::now_v7().to_string())
            .bind(company.to_string())
            .bind(agent.to_string())
            .bind(run.issue_id.to_string())
            .bind(key)
            .bind(AT)
            .bind(AT)
            .execute(state.store.pool())
            .await
            .expect("seed cost");
        }
        let uri = format!("{}/{}", runs_uri(cid, skill), run.id);
        let (status, body) = send(router.clone(), request(Method::GET, &uri, true)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["cost"]["costCents"],
            json!(2.5),
            "sub-cents divided: {body}"
        );
        assert_eq!(body["cost"]["inputTokens"], json!(10));
        assert_eq!(body["cost"]["cachedInputTokens"], json!(2));
        assert_eq!(body["cost"]["outputTokens"], json!(5));
        let descriptor = &body["agentConfigSnapshot"];
        assert_eq!(descriptor["agentId"], json!(agent));
        assert_eq!(descriptor["name"], json!("Agent A"));
        assert_eq!(descriptor["model"], json!("gpt-x"));
        assert_eq!(descriptor["adapterConfig"], Value::Null);
        assert_eq!(descriptor["runtimeConfig"], Value::Null);
        assert_eq!(descriptor["assignedSkills"], Value::Null);
        assert_eq!(descriptor["instructionsRef"], Value::Null);
        let serialized = body.to_string();
        assert!(
            !serialized.contains("SECRET"),
            "no secrets leak: {serialized}"
        );
        assert!(
            !serialized.contains("/etc/private"),
            "no instructions path: {serialized}"
        );
    }

    #[tokio::test]
    async fn private_project_runs_stay_private_after_expiry() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "PP").await;
        let skill = seed_skill(&state, cid).await;
        let agent = seed_agent(&state, cid).await;
        let version = seed_version(&state, cid, skill, "[]", None).await;
        let project = state
            .store
            .create_project(cid, None, "Secret Proj", None)
            .await
            .expect("project");
        sqlx::query("UPDATE projects SET visibility = 'private' WHERE id = ?")
            .bind(project.id.to_string())
            .execute(state.store.pool())
            .await
            .expect("privatize project");
        let user_a = member_actor(&state, cid, "member", false).await;
        let user_b = member_actor(&state, cid, "viewer", false).await;
        let Actor::Board { user_id: a_id, .. } = &user_a else {
            panic!("board actor");
        };
        sqlx::query(
            "INSERT INTO project_access_members \
             (id, company_id, project_id, subject_type, subject_id, created_at) \
             VALUES (?, ?, ?, 'user', ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(project.id.to_string())
        .bind(a_id.to_string())
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("grant project access to A");
        let run = seed_run(&state, cid, skill, agent, version, None, "private snap").await;
        sqlx::query("UPDATE issues SET project_id = ?, visibility = 'private' WHERE id = ?")
            .bind(project.id.to_string())
            .bind(run.issue_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("bind run to project");

        let list_for = |actor: Actor| {
            let state = state.clone();
            async move {
                list_runs(
                    State(state),
                    actor,
                    Path((cid.to_string(), skill.to_string())),
                    Ok(Query(vec![])),
                )
                .await
            }
        };
        let resp_a = list_for(user_a.clone()).await.expect("A list");
        assert_eq!(resp_a.status(), StatusCode::OK);
        let a_body = to_bytes(resp_a.into_body(), usize::MAX)
            .await
            .expect("A body");
        let a_json: Value = serde_json::from_slice(&a_body).expect("A json");
        assert_eq!(
            a_json.as_array().expect("array").len(),
            1,
            "A sees run: {a_json}"
        );
        let resp_b = list_for(user_b.clone()).await.expect("B list");
        assert_eq!(resp_b.status(), StatusCode::OK);
        let b_body = to_bytes(resp_b.into_body(), usize::MAX)
            .await
            .expect("B body");
        let b_json: Value = serde_json::from_slice(&b_body).expect("B json");
        assert_eq!(b_json, json!([]), "B filtered out: {b_json}");
        let resp_b_detail = get_run(
            State(state.clone()),
            user_b.clone(),
            Path((cid.to_string(), skill.to_string(), run.id.to_string())),
        )
        .await
        .expect("B detail call");
        assert_eq!(
            resp_b_detail.status(),
            StatusCode::NOT_FOUND,
            "B detail masked"
        );
        // Expire the harness: privacy must survive expiry.
        sqlx::query(
            "UPDATE company_skill_test_runs \
             SET harness_issue_deleted_at = '2026-06-02T00:00:00.000Z', \
                 harness_issue_expires_at = '2026-06-01T00:00:00.000Z' \
             WHERE id = ?",
        )
        .bind(run.id.to_string())
        .execute(state.store.pool())
        .await
        .expect("expire harness");
        let resp_a_detail = get_run(
            State(state.clone()),
            user_a,
            Path((cid.to_string(), skill.to_string(), run.id.to_string())),
        )
        .await
        .expect("A detail after expiry");
        assert_eq!(
            resp_a_detail.status(),
            StatusCode::OK,
            "A still sees saved run"
        );
        let resp_b_detail = get_run(
            State(state.clone()),
            user_b,
            Path((cid.to_string(), skill.to_string(), run.id.to_string())),
        )
        .await
        .expect("B detail after expiry");
        assert_eq!(
            resp_b_detail.status(),
            StatusCode::NOT_FOUND,
            "B still masked"
        );
    }

    #[tokio::test]
    async fn test_run_reads_do_not_expire_or_execute() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "NE").await;
        let other = seed_company(&state, "NF").await;
        let skill = seed_skill(&state, cid).await;
        let agent = seed_agent(&state, cid).await;
        let version = seed_version(&state, cid, skill, "[]", None).await;
        let run = seed_run(&state, cid, skill, agent, version, None, "stable").await;
        let uri = format!("{}/{}", runs_uri(cid, skill), run.id);
        let row_before: (String, String) =
            sqlx::query_as("SELECT updated_at, status FROM company_skill_test_runs WHERE id = ?")
                .bind(run.id.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("read row before");
        let wakes = |state: &AppState| {
            let pool = state.store.pool().clone();
            let issue = run.issue_id.to_string();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM heartbeat_runs WHERE issue_id = ?",
                )
                .bind(issue)
                .fetch_one(&pool)
                .await
                .expect("count wakeups")
            }
        };
        let wakes_before = wakes(&state).await;
        let (status1, first) = send(router.clone(), request(Method::GET, &uri, true)).await;
        let (status2, second) = send(router.clone(), request(Method::GET, &uri, true)).await;
        assert_eq!(status1, StatusCode::OK);
        assert_eq!(status2, StatusCode::OK);
        assert_eq!(first["status"], second["status"], "stable reads");
        assert_eq!(first["harnessContent"], second["harnessContent"]);
        let row_after: (String, String) =
            sqlx::query_as("SELECT updated_at, status FROM company_skill_test_runs WHERE id = ?")
                .bind(run.id.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("read row after");
        assert_eq!(row_before, row_after, "reads mutate nothing");
        assert_eq!(wakes(&state).await, wakes_before, "reads wake nothing");
        // Expired marking: expires <= deleted -> "expired".
        sqlx::query(
            "UPDATE company_skill_test_runs \
             SET harness_issue_deleted_at = '2026-06-02T00:00:00.000Z', \
                 harness_issue_expires_at = '2026-06-01T00:00:00.000Z' \
             WHERE id = ?",
        )
        .bind(run.id.to_string())
        .execute(state.store.pool())
        .await
        .expect("mark expired");
        let (status, body) = send(router.clone(), request(Method::GET, &uri, true)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["harnessContent"]["available"], json!(false));
        assert_eq!(
            body["harnessContent"]["unavailableReason"],
            json!("expired")
        );
        assert_eq!(body["harnessIssue"], Value::Null);
        assert_eq!(body["documents"], json!([]));
        assert_eq!(body["taskExpired"], json!(true));
        assert_eq!(
            body["inputSnapshot"],
            json!("stable"),
            "saved fields remain"
        );
        // Deleted marking without expiry -> "deleted".
        sqlx::query(
            "UPDATE company_skill_test_runs \
             SET harness_issue_deleted_at = '2026-06-03T00:00:00.000Z', \
                 harness_issue_expires_at = NULL \
             WHERE id = ?",
        )
        .bind(run.id.to_string())
        .execute(state.store.pool())
        .await
        .expect("mark deleted");
        let (status, body) = send(router.clone(), request(Method::GET, &uri, true)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["harnessContent"]["unavailableReason"],
            json!("deleted")
        );
        // Missing harness: run row (in this company) pointing at an
        // issue owned by another company reads "missing".
        let foreign_agent = seed_agent(&state, other).await;
        let foreign_run = seed_run(&state, other, skill, foreign_agent, version, None, "x").await;
        let missing_run_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO company_skill_test_runs \
             (id, company_id, skill_id, input_id, input_snapshot, skill_version_id, \
              agent_id, agent_config_snapshot, issue_id, harness_issue_description, \
              status, output_document_key, output_snapshot, created_at, updated_at) \
             VALUES (?, ?, ?, NULL, 'ghost', ?, ?, '{}', ?, 'ghost', 'queued', \
              'output', '', ?, ?)",
        )
        .bind(missing_run_id.to_string())
        .bind(cid.to_string())
        .bind(skill.to_string())
        .bind(version.to_string())
        .bind(agent.to_string())
        .bind(foreign_run.issue_id.to_string())
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed ghost run");
        let ghost_uri = format!("{}/{}", runs_uri(cid, skill), missing_run_id);
        let (status, body) = send(router.clone(), request(Method::GET, &ghost_uri, true)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["harnessContent"]["unavailableReason"],
            json!("missing")
        );
        assert_eq!(body["harnessIssue"], Value::Null);
        assert_eq!(body["interactions"], json!([]));
    }
}
