//! Personal sidebar Recents routes (P02, migration 0061):
//! `GET`/`POST /api/companies/{cid}/recent-tasks/me`,
//! `POST /api/companies/{cid}/recent-tasks/me/import`, and
//! `DELETE /api/companies/{cid}/recent-tasks/me/{issueId}`.
//! The list is personal to the board caller and never shows
//! or confirms a task the person may not read: rows whose task
//! became unreadable stay stored but are filtered out, and a
//! hidden, missing, or other-company task all answer the same
//! 404.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use paperclip_db::{RECENT_TASKS_MAX_ENTRIES, RecentTaskRow, StoreError};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/{cid}/recent-tasks/me", get(list_tasks))
        .route("/api/companies/{cid}/recent-tasks/me", post(record_task))
        .route(
            "/api/companies/{cid}/recent-tasks/me/import",
            post(import_tasks),
        )
        .route(
            "/api/companies/{cid}/recent-tasks/me/{issueId}",
            delete(delete_task),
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

fn item_json(row: &RecentTaskRow) -> Value {
    json!({
        "issueId": row.issue_id.to_string(),
        "recordedAt": row.recorded_at,
    })
}

/// The three `set_preference` company checks, in order. Viewers
/// pass `can_access_company`, so they may keep their own list.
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
    details: &Value,
) {
    if let Err(err) = state
        .store
        .log_activity(
            company_id,
            "user",
            user_id,
            action,
            "company",
            &company_id.to_string(),
            None,
            None,
            details,
        )
        .await
    {
        tracing::warn!(%err, %user_id, %company_id, "recent task activity log failed");
    }
}

/// The subset of `ids` the actor may read in this company,
/// unchanged when empty. Shared with the tree-control rule for
/// private tasks and private projects.
async fn readable_ids(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    ids: BTreeSet<Uuid>,
) -> Result<BTreeSet<Uuid>, ApiError> {
    if ids.is_empty() {
        return Ok(ids);
    }
    let Some(reader) = crate::routes_tree_control::tree_board_actor(actor) else {
        return Ok(BTreeSet::new());
    };
    let readable = state
        .store
        .readable_tree_issues(company_id, &reader, &ids)
        .await
        .map_err(ApiError::from)?;
    Ok(readable)
}

async fn list_body(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    user_id: &str,
) -> Result<Value, ApiError> {
    let rows = state
        .store
        .list_recent_tasks(company_id, user_id)
        .await
        .map_err(ApiError::from)?;
    let ids: BTreeSet<Uuid> = rows.iter().map(|row| row.issue_id).collect();
    let readable = readable_ids(state, actor, company_id, ids).await?;
    let entries: Vec<Value> = rows
        .iter()
        .filter(|row| readable.contains(&row.issue_id))
        .map(item_json)
        .collect();
    Ok(json!({ "entries": entries }))
}

// -- validation --------------------------------------------------------------

fn bad(message: &str) -> ApiError {
    ApiError::bad_request(message)
}

fn parse_issue_id(value: Option<&Value>) -> Result<Uuid, ApiError> {
    let Some(Value::String(text)) = value else {
        return Err(bad("issueId must be a UUID"));
    };
    Uuid::parse_str(text).map_err(|_| bad("issueId must be a UUID"))
}

fn object_body(body: &Value) -> Result<&serde_json::Map<String, Value>, ApiError> {
    body.as_object()
        .ok_or_else(|| bad("request body must be a JSON object"))
}

fn parse_record_body(body: &Value) -> Result<(Uuid, bool), ApiError> {
    let object = object_body(body)?;
    let issue_id = parse_issue_id(object.get("issueId"))?;
    let touch = match object.get("touch") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(bad("touch must be a boolean")),
    };
    Ok((issue_id, touch))
}

fn parse_import_body(body: &Value) -> Result<Vec<(Uuid, OffsetDateTime)>, ApiError> {
    let object = object_body(body)?;
    let Some(Value::Array(items)) = object.get("entries") else {
        return Err(bad("entries must be a list of at most 200 items"));
    };
    if items.len() > RECENT_TASKS_MAX_ENTRIES {
        return Err(bad("entries must be a list of at most 200 items"));
    }
    let mut entries = Vec::with_capacity(items.len());
    for item in items {
        let entry = item.as_object();
        let issue_id = parse_issue_id(entry.and_then(|e| e.get("issueId")))?;
        let recorded_raw = entry.and_then(|e| e.get("recordedAt"));
        let Some(Value::String(text)) = recorded_raw else {
            return Err(bad("recordedAt must be an ISO timestamp"));
        };
        let recorded_at = OffsetDateTime::parse(text, &Rfc3339)
            .map_err(|_| bad("recordedAt must be an ISO timestamp"))?;
        entries.push((issue_id, recorded_at));
    }
    Ok(entries)
}

// -- handlers ----------------------------------------------------------------

async fn list_tasks(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    actor.require_board()?;
    let user_id = crate::routes_issues::board_user_id(&actor);
    let company_id = company_access(&state, &actor, &cid).await?;
    let body = list_body(&state, &actor, company_id, &user_id).await?;
    json_response(StatusCode::OK, body)
}

async fn record_task(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    actor.require_board()?;
    let user_id = crate::routes_issues::board_user_id(&actor);
    let company_id = company_access(&state, &actor, &cid).await?;
    let (issue_id, touch) = parse_record_body(&body)?;
    let issue = match state.store.get_issue(issue_id).await {
        Ok(issue) if issue.company_id == company_id => issue,
        Ok(_) => return Err(ApiError::not_found("Issue not found")),
        Err(StoreError::NotFound(_)) => return Err(ApiError::not_found("Issue not found")),
        Err(err) => return Err(ApiError::from(err)),
    };
    let readable = readable_ids(&state, &actor, company_id, BTreeSet::from([issue_id])).await?;
    if !readable.contains(&issue_id) {
        return Err(ApiError::not_found("Issue not found"));
    }
    let activity_at = issue.updated_at;
    let entry = state
        .store
        .record_recent_task(company_id, &user_id, issue_id, touch, activity_at)
        .await
        .map_err(ApiError::from)?;
    let value = match &entry {
        Some(row) => {
            let details = json!({ "userId": user_id });
            log_activity_best_effort(
                &state,
                company_id,
                &user_id,
                "recent_tasks.recorded",
                &details,
            )
            .await;
            json!({ "entry": item_json(row) })
        }
        None => json!({ "entry": Value::Null }),
    };
    json_response(StatusCode::OK, value)
}

async fn import_tasks(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    actor.require_board()?;
    let user_id = crate::routes_issues::board_user_id(&actor);
    let company_id = company_access(&state, &actor, &cid).await?;
    let entries = parse_import_body(&body)?;
    let ids: BTreeSet<Uuid> = entries.iter().map(|(id, _)| *id).collect();
    let readable = readable_ids(&state, &actor, company_id, ids).await?;
    let visible: Vec<(Uuid, OffsetDateTime)> = entries
        .into_iter()
        .filter(|(id, _)| readable.contains(id))
        .collect();
    let count = state
        .store
        .import_recent_tasks(company_id, &user_id, &visible)
        .await
        .map_err(ApiError::from)?;
    if count > 0 {
        let details = json!({ "userId": user_id, "count": count });
        log_activity_best_effort(
            &state,
            company_id,
            &user_id,
            "recent_tasks.imported",
            &details,
        )
        .await;
    }
    let body = list_body(&state, &actor, company_id, &user_id).await?;
    json_response(StatusCode::OK, body)
}

async fn delete_task(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, issue_id)): Path<(String, String)>,
) -> HandlerResult {
    actor.require_board()?;
    let user_id = crate::routes_issues::board_user_id(&actor);
    let company_id = company_access(&state, &actor, &cid).await?;
    let issue_id = Uuid::parse_str(&issue_id).map_err(|_| bad("issueId must be a UUID"))?;
    let removed = state
        .store
        .remove_recent_task(company_id, &user_id, issue_id)
        .await
        .map_err(ApiError::from)?;
    if removed {
        let details = json!({ "userId": user_id });
        log_activity_best_effort(
            &state,
            company_id,
            &user_id,
            "recent_tasks.removed",
            &details,
        )
        .await;
    }
    Ok((
        StatusCode::NO_CONTENT,
        [(header::CACHE_CONTROL, "private, no-store")],
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request, header::HeaderMap};
    use tower::ServiceExt;

    use crate::routes_core;

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-recent-tasks-test-{}-{}",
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

    async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value, HeaderMap) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value, headers)
    }

    async fn create_company(router: &Router, prefix: &str) -> String {
        let (status, company, _) = send(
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

    async fn agent_key(router: &Router, cid: &str) -> String {
        let (status, agent, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/companies/{cid}/agents"),
                Some(json!({ "name": "Worker" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{agent}");
        let agent_id = agent["id"].as_str().expect("agent id");
        let (status, key_body, _) = send(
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

    async fn make_issue(state: &AppState, company_id: Uuid, title: &str) -> Uuid {
        state
            .store
            .create_issue(
                company_id,
                paperclip_db::NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: title.to_owned(),
                    description: None,
                    priority: paperclip_domain::IssuePriority::Medium,
                    assignee_agent_id: None,
                    assignee_user_id: None,
                    blocked_by_issue_ids: Vec::new(),
                },
            )
            .await
            .expect("issue")
            .id
    }

    async fn set_issue_updated_at(state: &AppState, issue_id: Uuid, text: &str) {
        sqlx::query("UPDATE issues SET updated_at = ? WHERE id = ?")
            .bind(text)
            .bind(issue_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("set updated_at");
    }

    async fn make_private(state: &AppState, issue_id: Uuid) {
        sqlx::query(
            "UPDATE issues SET visibility = 'private', created_by_user_id = 'someone-else', \
             responsible_user_id = 'someone-else' WHERE id = ?",
        )
        .bind(issue_id.to_string())
        .execute(state.store.pool())
        .await
        .expect("make private");
    }

    async fn count(state: &AppState) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM user_recent_tasks")
            .fetch_one(state.store.pool())
            .await
            .expect("count")
    }

    fn me_uri(cid: &str) -> String {
        format!("/api/companies/{cid}/recent-tasks/me")
    }

    async fn listed_ids(router: &Router, cid: &str) -> Vec<String> {
        let (status, body, _) = send(
            router.clone(),
            board_request(Method::GET, &me_uri(cid), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .filter_map(|e| e["issueId"].as_str().map(str::to_owned))
            .collect()
    }

    async fn record(router: &Router, cid: &str, issue_id: Uuid) -> (StatusCode, Value) {
        let (status, body, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &me_uri(cid),
                Some(json!({ "issueId": issue_id.to_string() })),
            ),
        )
        .await;
        (status, body)
    }

    #[tokio::test]
    async fn list_is_empty_at_first() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "EMP").await;
        let (status, body, headers) = send(
            router.clone(),
            board_request(Method::GET, &me_uri(&cid), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({ "entries": [] }));
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        assert_eq!(count(&state).await, 0);
    }

    #[tokio::test]
    async fn touching_moves_a_task_to_the_top() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "TOU").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let a = make_issue(&state, company_id, "A").await;
        let b = make_issue(&state, company_id, "B").await;
        assert_eq!(record(&router, &cid, a).await.0, StatusCode::OK);
        assert_eq!(record(&router, &cid, b).await.0, StatusCode::OK);
        assert_eq!(
            listed_ids(&router, &cid).await,
            vec![b.to_string(), a.to_string()]
        );
        assert_eq!(record(&router, &cid, a).await.0, StatusCode::OK);
        assert_eq!(
            listed_ids(&router, &cid).await,
            vec![a.to_string(), b.to_string()]
        );
    }

    #[tokio::test]
    async fn a_passive_task_is_placed_by_its_last_change() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "PAS").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let a = make_issue(&state, company_id, "A").await;
        let b = make_issue(&state, company_id, "B").await;
        let c = make_issue(&state, company_id, "C").await;
        assert_eq!(record(&router, &cid, a).await.0, StatusCode::OK);
        assert_eq!(record(&router, &cid, b).await.0, StatusCode::OK);
        // Deterministic recorded times: A oldest, B newest, C between.
        for (issue_id, at) in [
            (a, "2020-01-01T00:00:01.000Z"),
            (b, "2020-01-01T00:00:03.000Z"),
        ] {
            sqlx::query("UPDATE user_recent_tasks SET recorded_at = ? WHERE issue_id = ?")
                .bind(at)
                .bind(issue_id.to_string())
                .execute(state.store.pool())
                .await
                .expect("arrange recorded_at");
        }
        set_issue_updated_at(&state, c, "2020-01-01T00:00:02.000Z").await;
        let (status, body, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &me_uri(&cid),
                Some(json!({ "issueId": c.to_string(), "touch": false })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["entry"]["issueId"], c.to_string());
        assert_eq!(
            listed_ids(&router, &cid).await,
            vec![b.to_string(), c.to_string(), a.to_string()]
        );
        let (status, body, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &me_uri(&cid),
                Some(json!({ "issueId": a.to_string(), "touch": false })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({ "entry": Value::Null }));
        assert_eq!(
            listed_ids(&router, &cid).await,
            vec![b.to_string(), c.to_string(), a.to_string()]
        );
    }

    #[tokio::test]
    async fn a_passive_task_older_than_the_list_goes_last() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "OLD").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let a = make_issue(&state, company_id, "A").await;
        let c = make_issue(&state, company_id, "C").await;
        assert_eq!(record(&router, &cid, a).await.0, StatusCode::OK);
        set_issue_updated_at(&state, c, "1970-01-01T00:00:01.000Z").await;
        let (status, body, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &me_uri(&cid),
                Some(json!({ "issueId": c.to_string(), "touch": false })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            listed_ids(&router, &cid).await,
            vec![a.to_string(), c.to_string()]
        );
    }

    #[tokio::test]
    async fn lists_are_personal_and_per_company() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "PER").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let other_cid = create_company(&router, "OTH").await;
        let other_company = Uuid::parse_str(&other_cid).expect("other cid");
        let mine = make_issue(&state, company_id, "Mine").await;
        let theirs_task = make_issue(&state, other_company, "Theirs").await;
        assert_eq!(record(&router, &cid, mine).await.0, StatusCode::OK);

        let second = session_board(Uuid::new_v4(), vec![company_id]);
        let response = list_tasks(State(state.clone()), second, Path(cid.clone()))
            .await
            .expect("second person lists");
        let body = body_of(response).await;
        assert_eq!(body, json!({ "entries": [] }));

        let (status, body) = record(&router, &cid, theirs_task).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Issue not found");
    }

    #[tokio::test]
    async fn hidden_and_missing_tasks_get_the_same_404() {
        let (_router, state) = local_router().await;
        let company = state
            .store
            .create_company("HideCo", "HID")
            .await
            .expect("company");
        let private = make_issue(&state, company.id, "Private").await;
        make_private(&state, private).await;
        let member = session_board(Uuid::new_v4(), vec![company.id]);
        let mut bodies = Vec::new();
        for issue_id in [private, Uuid::new_v4()] {
            let status = status_of(
                record_task(
                    State(state.clone()),
                    member.clone(),
                    Path(company.id.to_string()),
                    Json(json!({ "issueId": issue_id.to_string() })),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            let err = record_task(
                State(state.clone()),
                member.clone(),
                Path(company.id.to_string()),
                Json(json!({ "issueId": issue_id.to_string() })),
            )
            .await
            .expect_err("404");
            bodies.push(err.into_response());
        }
        let mut texts = Vec::new();
        for response in bodies {
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("body");
            texts.push(String::from_utf8(bytes.to_vec()).expect("utf8"));
        }
        assert_eq!(texts.len(), 2);
        assert_eq!(texts[0], texts[1]);
        assert_eq!(count(&state).await, 0);
    }

    #[tokio::test]
    async fn a_task_that_becomes_hidden_leaves_the_list() {
        let (_router, state) = local_router().await;
        let company = state
            .store
            .create_company("FadeCo", "FAD")
            .await
            .expect("company");
        let member = session_board(Uuid::new_v4(), vec![company.id]);
        let issue_id = make_issue(&state, company.id, "A").await;
        let status = status_of(
            record_task(
                State(state.clone()),
                member.clone(),
                Path(company.id.to_string()),
                Json(json!({ "issueId": issue_id.to_string() })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        make_private(&state, issue_id).await;
        let response = list_tasks(State(state.clone()), member, Path(company.id.to_string()))
            .await
            .expect("list");
        let body = body_of(response).await;
        assert_eq!(body, json!({ "entries": [] }));
        assert_eq!(count(&state).await, 1);
    }

    #[tokio::test]
    async fn import_keeps_later_times_and_skips_unknown_tasks() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "IMP").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let a = make_issue(&state, company_id, "A").await;
        let b = make_issue(&state, company_id, "B").await;
        assert_eq!(record(&router, &cid, a).await.0, StatusCode::OK);
        let (status, body, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{}/import", me_uri(&cid)),
                Some(json!({
                    "entries": [
                        { "issueId": a.to_string(), "recordedAt": "2020-01-01T00:00:00.000Z" },
                        { "issueId": b.to_string(), "recordedAt": "2020-01-01T00:00:00.000Z" },
                        { "issueId": Uuid::new_v4().to_string(), "recordedAt": "2020-01-01T00:00:00.000Z" },
                    ]
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            listed_ids(&router, &cid).await,
            vec![a.to_string(), b.to_string()]
        );
        let details: String = sqlx::query_scalar(
            "SELECT details FROM activity_log WHERE action = 'recent_tasks.imported'",
        )
        .fetch_one(state.store.pool())
        .await
        .expect("import activity");
        let parsed: Value = serde_json::from_str(&details).expect("details json");
        assert_eq!(parsed["count"], 2);
    }

    #[tokio::test]
    async fn import_never_holds_more_than_200() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "MAX").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let a = make_issue(&state, company_id, "A").await;
        let b = make_issue(&state, company_id, "B").await;
        assert_eq!(record(&router, &cid, a).await.0, StatusCode::OK);
        let (status, _, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{}/import", me_uri(&cid)),
                Some(json!({
                    "entries": [
                        { "issueId": b.to_string(), "recordedAt": "1970-01-01T00:00:02.000Z" }
                    ]
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let mut entries = Vec::new();
        for second in 10..210 {
            let issue_id = make_issue(&state, company_id, "Bulk").await;
            let at = OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(second);
            entries.push(json!({
                "issueId": issue_id.to_string(),
                "recordedAt": at.format(&Rfc3339).expect("rfc3339"),
            }));
        }
        let (status, body, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{}/import", me_uri(&cid)),
                Some(json!({ "entries": entries })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(count(&state).await, 200);
        let ids = listed_ids(&router, &cid).await;
        assert_eq!(ids.len(), 200);
        assert!(ids.contains(&a.to_string()), "A kept");
        assert!(!ids.contains(&b.to_string()), "B evicted");
    }

    #[tokio::test]
    async fn import_skips_hidden_tasks() {
        let (_router, state) = local_router().await;
        let company = state
            .store
            .create_company("SkipCo", "SKP")
            .await
            .expect("company");
        let private = make_issue(&state, company.id, "Private").await;
        make_private(&state, private).await;
        let member = session_board(Uuid::new_v4(), vec![company.id]);
        let response = import_tasks(
            State(state.clone()),
            member,
            Path(company.id.to_string()),
            Json(json!({
                "entries": [
                    { "issueId": private.to_string(), "recordedAt": "2020-01-01T00:00:00.000Z" }
                ]
            })),
        )
        .await
        .expect("import");
        let body = body_of(response).await;
        assert_eq!(body, json!({ "entries": [] }));
        assert_eq!(count(&state).await, 0);
    }

    #[tokio::test]
    async fn bad_bodies_are_refused() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "BAD").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let issue_id = make_issue(&state, company_id, "A").await;
        let record_cases: Vec<(Value, &str)> = vec![
            (json!({}), "issueId must be a UUID"),
            (json!({ "issueId": "x" }), "issueId must be a UUID"),
            (
                json!({ "issueId": issue_id.to_string(), "touch": "yes" }),
                "touch must be a boolean",
            ),
            (json!([1, 2]), "request body must be a JSON object"),
        ];
        for (body, message) in record_cases {
            let (status, response, _) = send(
                router.clone(),
                board_request(Method::POST, &me_uri(&cid), Some(body)),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
            assert_eq!(response["error"], message);
        }
        let too_many: Vec<Value> = (0..201)
            .map(|_| {
                json!({
                    "issueId": Uuid::new_v4().to_string(),
                    "recordedAt": "2020-01-01T00:00:00.000Z",
                })
            })
            .collect();
        let import_cases: Vec<(Value, &str)> = vec![
            (
                json!({ "entries": too_many }),
                "entries must be a list of at most 200 items",
            ),
            (
                json!({
                    "entries": [
                        { "issueId": issue_id.to_string(), "recordedAt": "x" }
                    ]
                }),
                "recordedAt must be an ISO timestamp",
            ),
        ];
        for (body, message) in import_cases {
            let (status, response, _) = send(
                router.clone(),
                board_request(
                    Method::POST,
                    &format!("{}/import", me_uri(&cid)),
                    Some(body),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
            assert_eq!(response["error"], message);
        }
        assert_eq!(count(&state).await, 0);
    }

    #[tokio::test]
    async fn removing_is_quiet_and_repeatable() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "REM").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let issue_id = make_issue(&state, company_id, "A").await;
        assert_eq!(record(&router, &cid, issue_id).await.0, StatusCode::OK);
        for _ in 0..2 {
            let (status, body, _) = send(
                router.clone(),
                board_request(
                    Method::DELETE,
                    &format!("{}/{}", me_uri(&cid), issue_id),
                    None,
                ),
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        }
        assert!(listed_ids(&router, &cid).await.is_empty());
        let removed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log WHERE action = 'recent_tasks.removed'",
        )
        .fetch_one(state.store.pool())
        .await
        .expect("removed count");
        assert_eq!(removed, 1);
        let (status, body, _) = send(
            router.clone(),
            board_request(
                Method::DELETE,
                &format!("{}/not-a-uuid", me_uri(&cid)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "issueId must be a UUID");
    }

    #[tokio::test]
    async fn activity_never_names_the_task() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "ACT").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let issue_id = make_issue(&state, company_id, "A").await;
        assert_eq!(record(&router, &cid, issue_id).await.0, StatusCode::OK);
        let (status, _, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{}/import", me_uri(&cid)),
                Some(json!({
                    "entries": [
                        { "issueId": issue_id.to_string(), "recordedAt": "2020-01-01T00:00:00.000Z" }
                    ]
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = send(
            router.clone(),
            board_request(
                Method::DELETE,
                &format!("{}/{}", me_uri(&cid), issue_id),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let details_list: Vec<String> = sqlx::query_scalar(
            "SELECT details FROM activity_log WHERE action LIKE 'recent_tasks.%'",
        )
        .fetch_all(state.store.pool())
        .await
        .expect("activity details");
        assert_eq!(details_list.len(), 3);
        for details in &details_list {
            assert!(
                !details.contains(&issue_id.to_string()),
                "details name the task: {details}"
            );
        }
    }

    #[tokio::test]
    async fn viewers_keep_their_own_list() {
        let (_router, state) = local_router().await;
        let company = state
            .store
            .create_company("ViewCo", "VEW")
            .await
            .expect("company");
        let issue_id = make_issue(&state, company.id, "A").await;
        let viewer = viewer_board(Uuid::new_v4(), company.id);
        let status = status_of(
            record_task(
                State(state.clone()),
                viewer.clone(),
                Path(company.id.to_string()),
                Json(json!({ "issueId": issue_id.to_string() })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let response = list_tasks(State(state.clone()), viewer, Path(company.id.to_string()))
            .await
            .expect("viewer lists");
        let body = body_of(response).await;
        assert_eq!(body["entries"][0]["issueId"], issue_id.to_string());
    }

    #[tokio::test]
    async fn agents_and_signed_out_callers_are_refused() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "AGN").await;
        let key = agent_key(&router, &cid).await;
        let issue_id = Uuid::new_v4();
        let record_body = json!({ "issueId": issue_id.to_string() });
        let import_body = json!({ "entries": [] });
        let requests: Vec<(Method, String, Option<Value>)> = vec![
            (Method::GET, me_uri(&cid), None),
            (Method::POST, me_uri(&cid), Some(record_body.clone())),
            (
                Method::POST,
                format!("{}/import", me_uri(&cid)),
                Some(import_body),
            ),
            (
                Method::DELETE,
                format!("{}/{}", me_uri(&cid), issue_id),
                None,
            ),
        ];
        for (method, uri, body) in &requests {
            let (status, _, _) = send(
                router.clone(),
                agent_request(method.clone(), uri, &key, body.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
            let (status, _, _) = send(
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
        let issue_id = Uuid::new_v4();
        let requests: Vec<(Method, String, Option<Value>)> = vec![
            (Method::GET, me_uri(&missing), None),
            (
                Method::POST,
                me_uri(&missing),
                Some(json!({ "issueId": issue_id.to_string() })),
            ),
            (
                Method::POST,
                format!("{}/import", me_uri(&missing)),
                Some(json!({ "entries": [] })),
            ),
            (
                Method::DELETE,
                format!("{}/{}", me_uri(&missing), issue_id),
                None,
            ),
        ];
        for (method, uri, body) in &requests {
            let (status, response, _) = send(
                router.clone(),
                board_request(method.clone(), uri, body.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}: {response}");
        }
        // A company the caller cannot reach: direct non-member calls.
        let company = state
            .store
            .create_company("FarCo", "FAR")
            .await
            .expect("company");
        let outsider = session_board(Uuid::new_v4(), vec![]);
        let cid = company.id.to_string();
        let statuses = [
            status_of(list_tasks(State(state.clone()), outsider.clone(), Path(cid.clone())).await)
                .await,
            status_of(
                record_task(
                    State(state.clone()),
                    outsider.clone(),
                    Path(cid.clone()),
                    Json(json!({ "issueId": issue_id.to_string() })),
                )
                .await,
            )
            .await,
            status_of(
                import_tasks(
                    State(state.clone()),
                    outsider.clone(),
                    Path(cid.clone()),
                    Json(json!({ "entries": [] })),
                )
                .await,
            )
            .await,
            status_of(
                delete_task(
                    State(state.clone()),
                    outsider,
                    Path((cid, issue_id.to_string())),
                )
                .await,
            )
            .await,
        ];
        assert!(
            statuses.iter().all(|s| *s == StatusCode::NOT_FOUND),
            "{statuses:?}"
        );
        assert_eq!(count(&state).await, 0);
    }
}
