//! Joined and starred projects, agents, and documents (P03,
//! migration 0062): `GET /api/companies/{cid}/resource-memberships/me`
//! and one `PUT` per resource kind. All of it is personal to
//! the board caller: rows are keyed by `board_user_id`
//! (`local-board` for the local board), viewers may change
//! their own choices, and nobody sees or changes another
//! person's choices.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use paperclip_db::{MembershipChange, MembershipKind, ResourceMembershipRow};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/resource-memberships/me",
            get(get_summary),
        )
        .route(
            "/api/companies/{cid}/resource-memberships/me/projects/{projectId}",
            put(put_project),
        )
        .route(
            "/api/companies/{cid}/resource-memberships/me/agents/{agentId}",
            put(put_agent),
        )
        .route(
            "/api/companies/{cid}/resource-memberships/me/documents/{documentId}",
            put(put_document),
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

/// The three `set_preference` company checks, in order. Viewers
/// pass `can_access_company`, so they may change their own
/// choices; `require_company` is never used here.
async fn company_access(state: &AppState, actor: &Actor, cid: &str) -> Result<Uuid, ApiError> {
    let company_id = Uuid::parse_str(cid).map_err(|_| ApiError::not_found("company not found"))?;
    if !actor.can_access_company(company_id) {
        return Err(ApiError::not_found(format!(
            "company {company_id} not found"
        )));
    }
    state.store.get_company(company_id).await?;
    Ok(company_id)
}

async fn log_activity_best_effort(
    state: &AppState,
    company_id: Uuid,
    user_id: &str,
    action: &str,
    resource_type: &str,
    resource_id: Uuid,
    details: &Value,
) {
    if let Err(err) = state
        .store
        .log_activity(
            company_id,
            "user",
            user_id,
            action,
            resource_type,
            &resource_id.to_string(),
            None,
            None,
            details,
        )
        .await
    {
        tracing::warn!(%err, %user_id, %company_id, "resource membership activity log failed");
    }
}

fn starred_rows(rows: &[ResourceMembershipRow]) -> Vec<&ResourceMembershipRow> {
    let mut starred: Vec<&ResourceMembershipRow> = rows
        .iter()
        .filter(|row| row.starred_at.is_some() && !row.hidden_from_stars)
        .collect();
    starred.sort_by(|a, b| {
        b.starred_at
            .cmp(&a.starred_at)
            .then_with(|| b.resource_id.cmp(&a.resource_id))
    });
    starred
}

fn summary_json(
    projects: &[ResourceMembershipRow],
    agents: &[ResourceMembershipRow],
    documents: &[ResourceMembershipRow],
) -> Value {
    let membership_map = |rows: &[ResourceMembershipRow]| {
        rows.iter()
            .map(|row| {
                (
                    row.resource_id.to_string(),
                    Value::String(row.state.clone()),
                )
            })
            .collect::<serde_json::Map<String, Value>>()
    };
    let starred_ids = |rows: &[ResourceMembershipRow]| {
        starred_rows(rows)
            .iter()
            .map(|row| Value::String(row.resource_id.to_string()))
            .collect::<Vec<Value>>()
    };
    let starred_times = |rows: &[ResourceMembershipRow]| {
        starred_rows(rows)
            .iter()
            .map(|row| {
                (
                    row.resource_id.to_string(),
                    Value::String(row.starred_at.clone().unwrap_or_default()),
                )
            })
            .collect::<serde_json::Map<String, Value>>()
    };
    let updated_at = projects
        .iter()
        .chain(agents.iter())
        .chain(documents.iter())
        .map(|row| row.updated_at.clone())
        .max();
    json!({
        "projectMemberships": Value::Object(membership_map(projects)),
        "agentMemberships": Value::Object(membership_map(agents)),
        "starredProjectIds": starred_ids(projects),
        "starredAgentIds": starred_ids(agents),
        "starredDocumentIds": starred_ids(documents),
        "projectStarredAt": Value::Object(starred_times(projects)),
        "agentStarredAt": Value::Object(starred_times(agents)),
        "documentStarredAt": Value::Object(starred_times(documents)),
        "updatedAt": updated_at,
    })
}

fn result_json(resource_type: &str, resource_id: Uuid, change: &MembershipChange) -> Value {
    json!({
        "resourceType": resource_type,
        "resourceId": resource_id.to_string(),
        "state": change.state,
        "starredAt": change.starred_at,
        "updatedAt": change.updated_at,
    })
}

// -- validation --------------------------------------------------------------

fn bad(message: &str) -> ApiError {
    ApiError::bad_request(message)
}

fn parse_membership_body(body: &Value) -> Result<(Option<&'static str>, Option<bool>), ApiError> {
    let Some(object) = body.as_object() else {
        return Err(bad("request body must be a JSON object"));
    };
    let state = match object.get("state") {
        None => None,
        Some(Value::String(text)) if text == "joined" => Some("joined"),
        Some(Value::String(text)) if text == "left" => Some("left"),
        Some(_) => return Err(bad("state must be joined or left")),
    };
    let starred = match object.get("starred") {
        None => None,
        Some(Value::Bool(value)) => Some(*value),
        Some(_) => return Err(bad("starred must be a boolean")),
    };
    if state.is_none() && starred.is_none() {
        return Err(bad("state or starred is required"));
    }
    if state == Some("left") && starred == Some(true) {
        return Err(bad("starred resources must be joined"));
    }
    Ok((state, starred))
}

fn parse_document_body(body: &Value) -> Result<bool, ApiError> {
    let Some(object) = body.as_object() else {
        return Err(bad("request body must be a JSON object"));
    };
    for key in object.keys() {
        if key != "starred" {
            return Err(ApiError::bad_request(format!("unknown field: {key}")));
        }
    }
    match object.get("starred") {
        Some(Value::Bool(value)) => Ok(*value),
        _ => Err(bad("starred must be a boolean")),
    }
}

fn parse_resource_id(raw: &str, not_found_text: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found(not_found_text))
}

// -- handlers ----------------------------------------------------------------

async fn get_summary(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    actor.require_board()?;
    let user_id = crate::routes_issues::board_user_id(&actor);
    let company_id = company_access(&state, &actor, &cid).await?;
    let readable =
        crate::services::authorization::readable_projects(&state.store, &actor, company_id).await?;
    let mut projects = state
        .store
        .list_resource_memberships(MembershipKind::Project, company_id, &user_id)
        .await
        .map_err(ApiError::from)?;
    projects.retain(|row| readable.contains(&row.resource_id));
    let agents = state
        .store
        .list_resource_memberships(MembershipKind::Agent, company_id, &user_id)
        .await
        .map_err(ApiError::from)?;
    let starred = state
        .store
        .list_resource_memberships(MembershipKind::Document, company_id, &user_id)
        .await
        .map_err(ApiError::from)?;
    let scope = crate::services::authorization::require_read_scope(&actor)?;
    let mut documents = Vec::with_capacity(starred.len());
    for row in starred {
        if state
            .store
            .document_readable(company_id, &scope, row.resource_id)
            .await?
        {
            documents.push(row);
        }
    }
    json_response(StatusCode::OK, summary_json(&projects, &agents, &documents))
}

fn membership_labels(kind: MembershipKind) -> (&'static str, &'static str) {
    match kind {
        MembershipKind::Project => ("project", "Project not found"),
        MembershipKind::Agent => ("agent", "Agent not found"),
        MembershipKind::Document => ("document", "Document not found"),
    }
}

async fn apply_membership(
    state: &AppState,
    company_id: Uuid,
    user_id: &str,
    kind: MembershipKind,
    resource_id: Uuid,
    membership_state: Option<&'static str>,
    starred: Option<bool>,
) -> HandlerResult {
    let (resource_type, not_found_text) = membership_labels(kind);
    let change = state
        .store
        .update_resource_membership(
            kind,
            company_id,
            user_id,
            resource_id,
            membership_state,
            starred,
        )
        .await
        .map_err(ApiError::from)?;
    let Some(change) = change else {
        return Err(ApiError::not_found(not_found_text));
    };
    if let Some(change_kind) = change.change_kind {
        let details = json!({
            "userId": user_id,
            "resourceType": resource_type,
            "resourceId": resource_id.to_string(),
            "state": change.state,
            "starredAt": change.starred_at,
            "starred": change.starred_at.is_some(),
            "policySource": "oss_default",
        });
        log_activity_best_effort(
            state,
            company_id,
            user_id,
            &format!("resource_membership.{change_kind}"),
            resource_type,
            resource_id,
            &details,
        )
        .await;
    }
    json_response(
        StatusCode::OK,
        result_json(resource_type, resource_id, &change),
    )
}

async fn put_project(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, project_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    actor.require_board()?;
    let user_id = crate::routes_issues::board_user_id(&actor);
    let company_id = company_access(&state, &actor, &cid).await?;
    let (membership_state, starred) = parse_membership_body(&body)?;
    let resource_id = parse_resource_id(&project_id, "Project not found")?;
    if !state
        .store
        .project_readable(
            company_id,
            &crate::services::authorization::require_read_scope(&actor)?,
            resource_id,
        )
        .await?
    {
        return Err(ApiError::not_found("Project not found"));
    }
    apply_membership(
        &state,
        company_id,
        &user_id,
        MembershipKind::Project,
        resource_id,
        membership_state,
        starred,
    )
    .await
}

async fn put_agent(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, agent_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    actor.require_board()?;
    let user_id = crate::routes_issues::board_user_id(&actor);
    let company_id = company_access(&state, &actor, &cid).await?;
    let (membership_state, starred) = parse_membership_body(&body)?;
    let resource_id = parse_resource_id(&agent_id, "Agent not found")?;
    apply_membership(
        &state,
        company_id,
        &user_id,
        MembershipKind::Agent,
        resource_id,
        membership_state,
        starred,
    )
    .await
}

async fn put_document(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, document_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    actor.require_board()?;
    let user_id = crate::routes_issues::board_user_id(&actor);
    let company_id = company_access(&state, &actor, &cid).await?;
    let starred = parse_document_body(&body)?;
    let resource_id = parse_resource_id(&document_id, "Document not found")?;
    if !state
        .store
        .document_readable(
            company_id,
            &crate::services::authorization::require_read_scope(&actor)?,
            resource_id,
        )
        .await?
    {
        return Err(ApiError::not_found("Document not found"));
    }
    apply_membership(
        &state,
        company_id,
        &user_id,
        MembershipKind::Document,
        resource_id,
        None,
        Some(starred),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    use crate::routes_core;

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-resource-memberships-test-{}-{}",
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
            .merge(routes())
            .with_state(state.clone());
        (router, state)
    }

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

    async fn make_project(router: &Router, cid: &str) -> Uuid {
        let (status, project) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/companies/{cid}/projects"),
                Some(json!({ "name": "Site" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{project}");
        Uuid::parse_str(project["id"].as_str().expect("project id")).expect("uuid")
    }

    async fn make_agent(router: &Router, cid: &str) -> (Uuid, String) {
        let (status, agent) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/companies/{cid}/agents"),
                Some(json!({ "name": "Worker" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{agent}");
        let agent_id = Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid");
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
        let key = key_body["key"].as_str().expect("plaintext key").to_owned();
        (agent_id, key)
    }

    async fn make_document(state: &AppState, company_id: Uuid) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO documents (id, company_id, latest_body, created_at, updated_at) \
             VALUES (?, ?, '', ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind("2026-01-01T00:00:00.000Z")
        .bind("2026-01-01T00:00:00.000Z")
        .execute(state.store.pool())
        .await
        .expect("document");
        id
    }

    fn session_board(user_id: Uuid, memberships: Vec<Uuid>) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships,
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        }
    }

    fn viewer_board(user_id: Uuid, company_id: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![company_id],
            read_only_companies: vec![company_id],
            read_only: false,
            restricted_key: false,
        }
    }

    async fn body_of(response: Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    }

    async fn status_of(result: HandlerResult) -> StatusCode {
        match result {
            Ok(response) => response.status(),
            Err(err) => err.status(),
        }
    }

    async fn count_table(state: &AppState, table: &str) -> i64 {
        let sql = format!("SELECT COUNT(*) FROM {table}");
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_one(state.store.pool())
            .await
            .expect("count")
    }

    async fn activity_count(state: &AppState, action: &str, entity_id: Uuid) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM activity_log WHERE action = ? AND entity_id = ?")
            .bind(action)
            .bind(entity_id.to_string())
            .fetch_one(state.store.pool())
            .await
            .expect("activity count")
    }

    fn me_uri(cid: &str) -> String {
        format!("/api/companies/{cid}/resource-memberships/me")
    }

    async fn summary(router: &Router, cid: &str) -> Value {
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &me_uri(cid), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn put(router: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
        send(router.clone(), board_request(Method::PUT, uri, Some(body))).await
    }

    #[tokio::test]
    async fn nothing_saved_reads_as_empty() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "EMP").await;
        let body = summary(&router, &cid).await;
        assert_eq!(
            body,
            json!({
                "projectMemberships": {},
                "agentMemberships": {},
                "starredProjectIds": [],
                "starredAgentIds": [],
                "starredDocumentIds": [],
                "projectStarredAt": {},
                "agentStarredAt": {},
                "documentStarredAt": {},
                "updatedAt": Value::Null,
            })
        );
        assert_eq!(count_table(&state, "project_memberships").await, 0);
        assert_eq!(count_table(&state, "agent_memberships").await, 0);
        assert_eq!(count_table(&state, "document_memberships").await, 0);
    }

    #[tokio::test]
    async fn leaving_twice_keeps_one_row_and_one_activity() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "LEV").await;
        let project = make_project(&router, &cid).await;
        let uri = format!("{}/projects/{}", me_uri(&cid), project);
        for _ in 0..2 {
            let (status, body) = put(&router, &uri, json!({ "state": "left" })).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["state"], "left");
            assert_eq!(body["starredAt"], Value::Null);
        }
        assert_eq!(count_table(&state, "project_memberships").await, 1);
        assert_eq!(
            activity_count(&state, "resource_membership.left", project).await,
            1
        );
    }

    #[tokio::test]
    async fn starring_keeps_the_first_time() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "STA").await;
        let project = make_project(&router, &cid).await;
        let uri = format!("{}/projects/{}", me_uri(&cid), project);
        let (status, first) = put(&router, &uri, json!({ "starred": true })).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let (status, second) = put(&router, &uri, json!({ "starred": true })).await;
        assert_eq!(status, StatusCode::OK, "{second}");
        assert_eq!(second["starredAt"], first["starredAt"]);
        let body = summary(&router, &cid).await;
        assert_eq!(body["starredProjectIds"], json!([project.to_string()]));
        assert_eq!(
            body["projectStarredAt"][project.to_string()],
            first["starredAt"]
        );
        assert_eq!(
            activity_count(&state, "resource_membership.starred", project).await,
            1
        );
        let details: String = sqlx::query_scalar(
            "SELECT details FROM activity_log WHERE action = 'resource_membership.starred'",
        )
        .fetch_one(state.store.pool())
        .await
        .expect("starred activity");
        let parsed: Value = serde_json::from_str(&details).expect("details json");
        assert_eq!(parsed["starred"], true);
    }

    #[tokio::test]
    async fn leaving_clears_the_star() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "CLR").await;
        let project = make_project(&router, &cid).await;
        let uri = format!("{}/projects/{}", me_uri(&cid), project);
        assert_eq!(
            put(&router, &uri, json!({ "starred": true })).await.0,
            StatusCode::OK
        );
        let (status, body) = put(&router, &uri, json!({ "state": "left" })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["starredAt"], Value::Null);
        assert_eq!(
            activity_count(&state, "resource_membership.left", project).await,
            1
        );
    }

    #[tokio::test]
    async fn starring_a_left_resource_joins_it() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "JON").await;
        let project = make_project(&router, &cid).await;
        let uri = format!("{}/projects/{}", me_uri(&cid), project);
        assert_eq!(
            put(&router, &uri, json!({ "state": "left" })).await.0,
            StatusCode::OK
        );
        let (status, body) = put(&router, &uri, json!({ "starred": true })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["state"], "joined");
        assert!(body["starredAt"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(
            activity_count(&state, "resource_membership.starred", project).await,
            1
        );
    }

    #[tokio::test]
    async fn unstarring_an_agent_keeps_it_joined() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "UNS").await;
        let (agent, _) = make_agent(&router, &cid).await;
        let uri = format!("{}/agents/{}", me_uri(&cid), agent);
        assert_eq!(
            put(&router, &uri, json!({ "starred": true })).await.0,
            StatusCode::OK
        );
        for _ in 0..2 {
            let (status, body) = put(&router, &uri, json!({ "starred": false })).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["state"], "joined");
            assert_eq!(body["starredAt"], Value::Null);
        }
        assert_eq!(count_table(&state, "agent_memberships").await, 1);
        assert_eq!(
            activity_count(&state, "resource_membership.unstarred", agent).await,
            1
        );
    }

    #[tokio::test]
    async fn archived_and_terminated_leave_the_starred_lists() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "ARC").await;
        let project = make_project(&router, &cid).await;
        let (agent, _) = make_agent(&router, &cid).await;
        assert_eq!(
            put(
                &router,
                &format!("{}/projects/{}", me_uri(&cid), project),
                json!({ "starred": true }),
            )
            .await
            .0,
            StatusCode::OK
        );
        assert_eq!(
            put(
                &router,
                &format!("{}/agents/{}", me_uri(&cid), agent),
                json!({ "starred": true }),
            )
            .await
            .0,
            StatusCode::OK
        );
        sqlx::query("UPDATE projects SET archived_at = '2026-01-02T00:00:00.000Z' WHERE id = ?")
            .bind(project.to_string())
            .execute(state.store.pool())
            .await
            .expect("archive");
        sqlx::query("UPDATE agents SET status = 'terminated' WHERE id = ?")
            .bind(agent.to_string())
            .execute(state.store.pool())
            .await
            .expect("terminate");
        let body = summary(&router, &cid).await;
        assert_eq!(body["projectMemberships"][project.to_string()], "joined");
        assert_eq!(body["agentMemberships"][agent.to_string()], "joined");
        assert_eq!(body["starredProjectIds"], json!([]));
        assert_eq!(body["starredAgentIds"], json!([]));
        assert_eq!(body["projectStarredAt"], json!({}));
        assert_eq!(body["agentStarredAt"], json!({}));
    }

    #[tokio::test]
    async fn archived_and_terminated_cannot_be_changed() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "NOCH").await;
        let project = make_project(&router, &cid).await;
        let (agent, _) = make_agent(&router, &cid).await;
        sqlx::query("UPDATE projects SET archived_at = '2026-01-02T00:00:00.000Z' WHERE id = ?")
            .bind(project.to_string())
            .execute(state.store.pool())
            .await
            .expect("archive");
        sqlx::query("UPDATE agents SET status = 'terminated' WHERE id = ?")
            .bind(agent.to_string())
            .execute(state.store.pool())
            .await
            .expect("terminate");
        let (status, body) = put(
            &router,
            &format!("{}/projects/{}", me_uri(&cid), project),
            json!({ "state": "left" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Project not found");
        let (status, body) = put(
            &router,
            &format!("{}/agents/{}", me_uri(&cid), agent),
            json!({ "state": "left" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Agent not found");
    }

    #[tokio::test]
    async fn documents_star_and_unstar() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "DOC").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let document = make_document(&state, company_id).await;
        let uri = format!("{}/documents/{}", me_uri(&cid), document);
        let (status, first) = put(&router, &uri, json!({ "starred": true })).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let (status, second) = put(&router, &uri, json!({ "starred": true })).await;
        assert_eq!(status, StatusCode::OK, "{second}");
        assert_eq!(second["starredAt"], first["starredAt"]);
        assert_eq!(count_table(&state, "document_memberships").await, 1);
        assert_eq!(
            activity_count(&state, "resource_membership.starred", document).await,
            1
        );
        for _ in 0..2 {
            let (status, body) = put(&router, &uri, json!({ "starred": false })).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["starredAt"], Value::Null);
        }
        assert_eq!(count_table(&state, "document_memberships").await, 0);
        assert_eq!(
            activity_count(&state, "resource_membership.unstarred", document).await,
            1
        );
    }

    #[tokio::test]
    async fn deleting_a_document_removes_its_star() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "DEL").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let document = make_document(&state, company_id).await;
        let (status, _) = put(
            &router,
            &format!("{}/documents/{}", me_uri(&cid), document),
            json!({ "starred": true }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        sqlx::query("DELETE FROM documents WHERE id = ?")
            .bind(document.to_string())
            .execute(state.store.pool())
            .await
            .expect("delete document");
        let body = summary(&router, &cid).await;
        assert_eq!(body["starredDocumentIds"], json!([]));
        assert_eq!(body["documentStarredAt"], json!({}));
    }

    #[tokio::test]
    async fn resources_of_other_companies_are_not_found() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "OWN").await;
        let other = create_company(&router, "FOR").await;
        let other_id = Uuid::parse_str(&other).expect("other cid");
        let project = make_project(&router, &other).await;
        let (agent, _) = make_agent(&router, &other).await;
        let document = make_document(&state, other_id).await;
        let cases: Vec<(String, &str, Uuid)> = vec![
            (
                format!("{}/projects/{}", me_uri(&cid), project),
                "Project not found",
                project,
            ),
            (
                format!("{}/agents/{}", me_uri(&cid), agent),
                "Agent not found",
                agent,
            ),
            (
                format!("{}/documents/{}", me_uri(&cid), document),
                "Document not found",
                document,
            ),
        ];
        for (uri, text, id) in cases {
            let (status, body) = put(&router, &uri, json!({ "starred": true })).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
            assert_eq!(body["error"], text);
            let unknown_uri = uri.replace(&id.to_string(), &Uuid::new_v4().to_string());
            let (unknown_status, unknown_body) =
                put(&router, &unknown_uri, json!({ "starred": true })).await;
            assert_eq!(unknown_status, StatusCode::NOT_FOUND, "{unknown_body}");
            assert_eq!(unknown_body["error"], text);
        }
        assert_eq!(count_table(&state, "project_memberships").await, 0);
        assert_eq!(count_table(&state, "agent_memberships").await, 0);
        assert_eq!(count_table(&state, "document_memberships").await, 0);
    }

    #[tokio::test]
    async fn bad_bodies_are_refused() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "BAD").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let project = make_project(&router, &cid).await;
        let document = make_document(&state, company_id).await;
        let project_uri = format!("{}/projects/{}", me_uri(&cid), project);
        let cases: Vec<(Value, &str)> = vec![
            (json!({}), "state or starred is required"),
            (json!({ "state": "gone" }), "state must be joined or left"),
            (json!({ "starred": "yes" }), "starred must be a boolean"),
            (json!({ "state": null }), "state must be joined or left"),
            (
                json!({ "state": "left", "starred": true }),
                "starred resources must be joined",
            ),
            (json!([1, 2]), "request body must be a JSON object"),
        ];
        for (body, message) in cases {
            let (status, response) = put(&router, &project_uri, body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
            assert_eq!(response["error"], message);
        }
        let document_uri = format!("{}/documents/{}", me_uri(&cid), document);
        let (status, response) = put(&router, &document_uri, json!({})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
        assert_eq!(response["error"], "starred must be a boolean");
        let (status, response) =
            put(&router, &document_uri, json!({ "starred": true, "x": 1 })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
        assert_eq!(response["error"], "unknown field: x");
        assert_eq!(count_table(&state, "project_memberships").await, 0);
        assert_eq!(count_table(&state, "document_memberships").await, 0);
    }

    #[tokio::test]
    async fn choices_are_private_to_each_person() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "PRV").await;
        let project = make_project(&router, &cid).await;
        let (status, _) = put(
            &router,
            &format!("{}/projects/{}", me_uri(&cid), project),
            json!({ "starred": true }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let second = session_board(Uuid::new_v4(), vec![company_id]);
        let response = get_summary(State(state.clone()), second, Path(cid.clone()))
            .await
            .expect("second person summary");
        let body = body_of(response).await;
        assert_eq!(body["projectMemberships"], json!({}));
        assert_eq!(body["starredProjectIds"], json!([]));
        assert_eq!(body["updatedAt"], Value::Null);
    }

    #[tokio::test]
    async fn viewers_may_change_their_own_choices() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "VEW").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let project = make_project(&router, &cid).await;
        let (agent, _) = make_agent(&router, &cid).await;
        let document = make_document(&state, company_id).await;
        let viewer = viewer_board(Uuid::new_v4(), company_id);
        let statuses = [
            status_of(
                put_project(
                    State(state.clone()),
                    viewer.clone(),
                    Path((cid.clone(), project.to_string())),
                    Json(json!({ "starred": true })),
                )
                .await,
            )
            .await,
            status_of(
                put_agent(
                    State(state.clone()),
                    viewer.clone(),
                    Path((cid.clone(), agent.to_string())),
                    Json(json!({ "starred": true })),
                )
                .await,
            )
            .await,
            status_of(
                put_document(
                    State(state.clone()),
                    viewer,
                    Path((cid.clone(), document.to_string())),
                    Json(json!({ "starred": true })),
                )
                .await,
            )
            .await,
        ];
        assert!(
            statuses.iter().all(|s| *s == StatusCode::OK),
            "{statuses:?}"
        );
    }

    #[tokio::test]
    async fn agents_and_signed_out_callers_are_refused() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "AGN").await;
        let (_agent, key) = make_agent(&router, &cid).await;
        let id = Uuid::new_v4();
        let requests: Vec<(Method, String, Option<Value>)> = vec![
            (Method::GET, me_uri(&cid), None),
            (
                Method::PUT,
                format!("{}/projects/{}", me_uri(&cid), id),
                Some(json!({ "starred": true })),
            ),
            (
                Method::PUT,
                format!("{}/agents/{}", me_uri(&cid), id),
                Some(json!({ "starred": true })),
            ),
            (
                Method::PUT,
                format!("{}/documents/{}", me_uri(&cid), id),
                Some(json!({ "starred": true })),
            ),
        ];
        for (method, uri, body) in &requests {
            let (status, _) = send(
                router.clone(),
                agent_request(method.clone(), uri, &key, body.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
            let (status, _) = send(
                router.clone(),
                anonymous_request(method.clone(), uri, body.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn other_companies_are_not_found() {
        let (router, state) = local_router().await;
        let _known = create_company(&router, "OWN").await;
        let missing = Uuid::new_v4().to_string();
        let id = Uuid::new_v4();
        let requests: Vec<(Method, String, Option<Value>)> = vec![
            (Method::GET, me_uri(&missing), None),
            (
                Method::PUT,
                format!("{}/projects/{}", me_uri(&missing), id),
                Some(json!({ "starred": true })),
            ),
            (
                Method::PUT,
                format!("{}/agents/{}", me_uri(&missing), id),
                Some(json!({ "starred": true })),
            ),
            (
                Method::PUT,
                format!("{}/documents/{}", me_uri(&missing), id),
                Some(json!({ "starred": true })),
            ),
        ];
        for (method, uri, body) in &requests {
            let (status, response) = send(
                router.clone(),
                board_request(method.clone(), uri, body.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}: {response}");
        }
        let company = state
            .store
            .create_company("FarCo", "FAR")
            .await
            .expect("company");
        let outsider = session_board(Uuid::new_v4(), vec![]);
        let cid = company.id.to_string();
        let statuses = [
            status_of(get_summary(State(state.clone()), outsider.clone(), Path(cid.clone())).await)
                .await,
            status_of(
                put_project(
                    State(state.clone()),
                    outsider.clone(),
                    Path((cid.clone(), id.to_string())),
                    Json(json!({ "starred": true })),
                )
                .await,
            )
            .await,
            status_of(
                put_agent(
                    State(state.clone()),
                    outsider.clone(),
                    Path((cid.clone(), id.to_string())),
                    Json(json!({ "starred": true })),
                )
                .await,
            )
            .await,
            status_of(
                put_document(
                    State(state.clone()),
                    outsider,
                    Path((cid.clone(), id.to_string())),
                    Json(json!({ "starred": true })),
                )
                .await,
            )
            .await,
        ];
        assert!(
            statuses.iter().all(|s| *s == StatusCode::NOT_FOUND),
            "{statuses:?}"
        );
        assert_eq!(count_table(&state, "project_memberships").await, 0);
    }
}
