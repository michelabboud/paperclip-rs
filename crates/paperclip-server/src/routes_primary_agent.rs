//! Personal primary agent routes (W4-01): `GET` and `PUT`
//! `/api/companies/{cid}/primary-agent/me` over the per-company
//! per-user `user_company_preferences` row (migration 0073).
//!
//! The preference user is always derived from the authenticated
//! board actor, never from the body. The gate is the
//! viewer-friendly personal-preference fence from the workspace
//! preferences precedent: company visibility first (inaccessible
//! companies answer 404 `resource not found`), then the company
//! must exist, then board admission. Viewers may read and set
//! their own preference.

use axum::Json;
use axum::extract::{Path, State, rejection::JsonRejection};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::{PrimaryAgentPreference, SetPrimaryAgent, StoreError};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route(
        "/api/companies/{cid}/primary-agent/me",
        get(get_primary).put(set_primary),
    )
}

fn preference_json(company_id: Uuid, user_id: &str, pref: &PrimaryAgentPreference) -> Value {
    json!({
        "companyId": company_id.to_string(),
        "userId": user_id,
        "primaryAgentId": pref.primary_agent_id.map(|id| id.to_string()),
        "initialized": pref.initialized,
    })
}

type HandlerResult = Result<Response, ApiError>;

fn ok_response(value: Value) -> HandlerResult {
    Ok((
        StatusCode::OK,
        [(header::CACHE_CONTROL, "private, no-store")],
        Json(value),
    )
        .into_response())
}

fn error_response(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

/// Personal board gate: signed-out callers get 401, then the
/// company fence (404 `resource not found` for bad, missing or
/// inaccessible companies), then board admission (agents of the
/// company get 403 `board access required`).
async fn gate(state: &AppState, actor: &Actor, cid: &str) -> Result<(Uuid, String), ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let company_id = Uuid::parse_str(cid).map_err(|_| ApiError::resource_not_found())?;
    if !actor.can_access_company(company_id) {
        return Err(ApiError::resource_not_found());
    }
    state
        .store
        .get_company(company_id)
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => ApiError::resource_not_found(),
            other => ApiError::from(other),
        })?;
    actor.require_board()?;
    Ok((company_id, crate::routes_issues::board_user_id(actor)))
}

async fn get_primary(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    let (company_id, user_id) = gate(&state, &actor, &cid).await?;
    let pref = state
        .store
        .get_primary_agent(company_id, &user_id)
        .await
        .map_err(ApiError::from)?;
    ok_response(preference_json(company_id, &user_id, &pref))
}

async fn set_primary(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> HandlerResult {
    let (company_id, user_id) = gate(&state, &actor, &cid).await?;
    let agent_id = match parse_body(body) {
        Ok(agent_id) => agent_id,
        Err(response) => return Ok(response),
    };
    match state
        .store
        .set_primary_agent(company_id, &user_id, agent_id)
        .await
        .map_err(ApiError::from)?
    {
        SetPrimaryAgent::Applied(pref) => ok_response(preference_json(company_id, &user_id, &pref)),
        SetPrimaryAgent::AgentNotFound => Err(ApiError::not_found("Agent not found")),
        SetPrimaryAgent::AgentUnavailable => Ok(error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Choose an active, approved agent as your primary.",
        )),
    }
}

/// Strict PUT body: exactly one field, `primaryAgentId`, holding
/// a UUID string. Every other shape answers the same 400.
fn parse_body(body: Result<Json<Value>, JsonRejection>) -> Result<Uuid, Response> {
    let bad = || {
        error_response(
            StatusCode::BAD_REQUEST,
            "primaryAgentId must be the only field and a UUID",
        )
    };
    let Ok(Json(value)) = body else {
        return Err(bad());
    };
    let Some(object) = value.as_object() else {
        return Err(bad());
    };
    if object.len() != 1 {
        return Err(bad());
    }
    match object.get("primaryAgentId") {
        Some(Value::String(text)) => Uuid::parse_str(text).map_err(|_| bad()),
        _ => Err(bad()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_core;
    use crate::routes_resource_memberships;
    use paperclip_domain::{AdapterType, AgentRole};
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
            "paperclip-primary-agent-route-test-{}-{}",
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
            .merge(routes_resource_memberships::routes())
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

    fn anonymous_request(method: Method, uri: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request")
    }

    async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn create_company(router: &Router, prefix: &str) -> Uuid {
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
        Uuid::parse_str(company["id"].as_str().expect("company id")).expect("uuid")
    }

    async fn agent_key(router: &Router, cid: Uuid) -> String {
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
        let agent_id = agent["id"].as_str().expect("agent id");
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

    fn uri(cid: Uuid) -> String {
        format!("/api/companies/{cid}/primary-agent/me")
    }

    async fn hire(state: &AppState, cid: Uuid, creator: &str, pending: bool) -> Uuid {
        state
            .store
            .create_agent(
                cid,
                "Hire",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some(creator),
                pending,
            )
            .await
            .expect("hire")
            .id
    }

    async fn pref_rows(state: &AppState, cid: Uuid, user_id: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM user_company_preferences WHERE company_id = ? AND user_id = ?",
        )
        .bind(cid.to_string())
        .bind(user_id)
        .fetch_one(state.store.pool())
        .await
        .expect("pref count")
    }

    async fn activity_count(state: &AppState, action: &str, entity_id: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log \
             WHERE action = ? AND entity_type = 'user_preference' AND entity_id = ?",
        )
        .bind(action)
        .bind(entity_id)
        .fetch_one(state.store.pool())
        .await
        .expect("activity count")
    }

    async fn membership(state: &AppState, cid: Uuid, user_id: &str, agent: Uuid) -> (String, bool) {
        let row: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT state, starred_at FROM agent_memberships \
             WHERE company_id = ? AND user_id = ? AND agent_id = ?",
        )
        .bind(cid.to_string())
        .bind(user_id)
        .bind(agent.to_string())
        .fetch_optional(state.store.pool())
        .await
        .expect("membership");
        match row {
            Some((state_text, starred)) => (state_text, starred.is_some()),
            None => ("joined".to_owned(), false),
        }
    }

    async fn leave_agent(router: &Router, cid: Uuid, agent: Uuid) {
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &format!("/api/companies/{cid}/resource-memberships/me/agents/{agent}"),
                Some(json!({ "state": "left" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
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

    fn viewer_board(user_id: Uuid, cid: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![cid],
            read_only_companies: vec![cid],
            read_only: true,
            restricted_key: false,
        }
    }

    async fn body_of(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn call_get(state: &AppState, actor: Actor, cid: Uuid) -> (StatusCode, Value) {
        match get_primary(State(state.clone()), actor, Path(cid.to_string())).await {
            Ok(response) => body_of(response).await,
            Err(err) => body_of(err.into_response()).await,
        }
    }

    async fn call_put(
        state: &AppState,
        actor: Actor,
        cid: Uuid,
        body: Value,
    ) -> (StatusCode, Value) {
        match set_primary(
            State(state.clone()),
            actor,
            Path(cid.to_string()),
            Ok(Json(body)),
        )
        .await
        {
            Ok(response) => body_of(response).await,
            Err(err) => body_of(err.into_response()).await,
        }
    }

    #[tokio::test]
    async fn empty_primary_is_a_read_only_default() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "EMP").await;
        for _ in 0..2 {
            let (status, body) =
                send(router.clone(), board_request(Method::GET, &uri(cid), None)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(
                body,
                json!({
                    "companyId": cid.to_string(),
                    "userId": "local-board",
                    "primaryAgentId": Value::Null,
                    "initialized": false,
                })
            );
        }
        assert_eq!(pref_rows(&state, cid, "local-board").await, 0);
    }

    #[tokio::test]
    async fn first_hire_initializes_once() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "HIRE").await;
        let first = hire(&state, cid, "user-1", true).await;
        let second = hire(&state, cid, "user-1", false).await;
        let pref = state
            .store
            .get_primary_agent(cid, "user-1")
            .await
            .expect("pref");
        assert_eq!(pref.primary_agent_id, Some(first));
        assert!(pref.initialized);
        assert_ne!(first, second);
        assert_eq!(
            activity_count(&state, "primary_agent.initialized", "user-1").await,
            1
        );
    }

    #[tokio::test]
    async fn selecting_primary_joins_and_preserves_star() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "SEL").await;
        let agent_a = hire(&state, cid, "maker", false).await;
        let agent_b = hire(&state, cid, "maker", false).await;

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &uri(cid),
                Some(json!({ "primaryAgentId": agent_a.to_string() })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["primaryAgentId"], agent_a.to_string());

        leave_agent(&router, cid, agent_a).await;
        let (status, body) =
            send(router.clone(), board_request(Method::GET, &uri(cid), None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["primaryAgentId"], Value::Null);
        assert_eq!(body["initialized"], true);

        // Re-select the left agent twice: joined, one initialization.
        for _ in 0..2 {
            let (status, body) = send(
                router.clone(),
                board_request(
                    Method::PUT,
                    &uri(cid),
                    Some(json!({ "primaryAgentId": agent_a.to_string() })),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        assert_eq!(
            membership(&state, cid, "local-board", agent_a).await,
            ("joined".to_owned(), false)
        );
        assert_eq!(
            activity_count(&state, "primary_agent.initialized", "local-board").await,
            1
        );
        // The re-selection after leaving is one update; the repeat is none.
        assert_eq!(
            activity_count(&state, "primary_agent.updated", "local-board").await,
            1
        );

        // Star the joined agent, then select another: the star survives.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &format!("/api/companies/{cid}/resource-memberships/me/agents/{agent_a}"),
                Some(json!({ "starred": true })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &uri(cid),
                Some(json!({ "primaryAgentId": agent_b.to_string() })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            membership(&state, cid, "local-board", agent_a).await,
            ("joined".to_owned(), true)
        );
    }

    #[tokio::test]
    async fn leave_or_termination_keeps_initialization_sticky() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "STK").await;
        let agent_a = hire(&state, cid, "local-board", false).await;

        let (status, body) =
            send(router.clone(), board_request(Method::GET, &uri(cid), None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["primaryAgentId"], agent_a.to_string());
        assert_eq!(body["initialized"], true);

        leave_agent(&router, cid, agent_a).await;
        let (status, body) =
            send(router.clone(), board_request(Method::GET, &uri(cid), None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["primaryAgentId"], Value::Null);
        assert_eq!(body["initialized"], true);

        // A later hire does not reselect.
        let agent_b = hire(&state, cid, "local-board", false).await;
        let (status, body) =
            send(router.clone(), board_request(Method::GET, &uri(cid), None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["primaryAgentId"], Value::Null);
        assert_eq!(body["initialized"], true);

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &uri(cid),
                Some(json!({ "primaryAgentId": agent_b.to_string() })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["primaryAgentId"], agent_b.to_string());

        state
            .store
            .terminate_agent(agent_b)
            .await
            .expect("terminate");
        let (status, body) =
            send(router.clone(), board_request(Method::GET, &uri(cid), None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["primaryAgentId"], Value::Null);
        assert_eq!(body["initialized"], true);
    }

    #[tokio::test]
    async fn primary_choices_are_personal() {
        let (_router, state) = local_router().await;
        let company = state
            .store
            .create_company("Alpha", "ALP")
            .await
            .expect("company");
        let cid = company.id;
        let agent = hire(&state, cid, "maker", false).await;
        let member_id = Uuid::new_v4();
        let viewer_id = Uuid::new_v4();

        let (status, body) = call_put(
            &state,
            session_board(member_id, vec![cid]),
            cid,
            json!({ "primaryAgentId": agent.to_string() }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["userId"], member_id.to_string());
        assert_eq!(body["primaryAgentId"], agent.to_string());

        let (status, body) = call_get(&state, viewer_board(viewer_id, cid), cid).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["userId"], viewer_id.to_string());
        assert_eq!(body["primaryAgentId"], Value::Null);
        assert_eq!(body["initialized"], false);

        let (status, body) = call_put(
            &state,
            viewer_board(viewer_id, cid),
            cid,
            json!({ "primaryAgentId": agent.to_string() }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["primaryAgentId"], agent.to_string());

        let (status, body) = call_get(&state, session_board(member_id, vec![cid]), cid).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["primaryAgentId"], agent.to_string());
    }

    #[tokio::test]
    async fn primary_gate_refuses_agents_and_signed_out() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "GTE").await;
        let key = agent_key(&router, cid).await;
        let agent = hire(&state, cid, "maker", false).await;
        let baseline = pref_rows(&state, cid, "local-board").await;

        for method in [Method::GET, Method::PUT] {
            let body = if method == Method::PUT {
                Some(json!({ "primaryAgentId": agent.to_string() }))
            } else {
                None
            };
            let (status, resp) = send(
                router.clone(),
                agent_request(method.clone(), &uri(cid), &key, body.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{resp}");
            assert_eq!(resp["error"], "board access required");

            let (status, resp) = send(router.clone(), anonymous_request(method, &uri(cid))).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{resp}");
            assert_eq!(resp["error"], "authentication required");
        }
        assert_eq!(pref_rows(&state, cid, "local-board").await, baseline);
    }

    #[tokio::test]
    async fn primary_fences_companies() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "FNC").await;
        state
            .store
            .create_company("Beta", "BET")
            .await
            .expect("company b");
        let foreign_agent = hire(&state, cid, "maker", false).await;

        // Unknown company.
        let unknown = Uuid::new_v4();
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &uri(unknown), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "resource not found");

        // Malformed company segment.
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, "/api/companies/nope/primary-agent/me", None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "resource not found");

        // Foreign agent id under an own company: 404, no preference.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &uri(cid),
                Some(json!({ "primaryAgentId": Uuid::new_v4().to_string() })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Agent not found");
        assert_eq!(pref_rows(&state, cid, "local-board").await, 0);

        // Member without access to the company.
        let (status, body) = call_get(&state, session_board(Uuid::new_v4(), vec![]), cid).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "resource not found");
        let _ = foreign_agent;
    }

    #[tokio::test]
    async fn primary_rejects_bad_payload_and_unavailable_agent() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "BAD").await;
        let pending = hire(&state, cid, "maker", true).await;
        let terminated = hire(&state, cid, "maker", false).await;
        state
            .store
            .terminate_agent(terminated)
            .await
            .expect("terminate");

        let bad_bodies = [
            json!({}),
            json!({ "primaryAgentId": Value::Null }),
            json!({ "primaryAgentId": "not-a-uuid" }),
            json!({ "primaryAgentId": 42 }),
            json!({ "primaryAgentId": Uuid::new_v4().to_string(), "userId": "someone" }),
            json!({ "userId": "someone" }),
            json!(["primaryAgentId"]),
        ];
        for bad_body in bad_bodies {
            let (status, body) = send(
                router.clone(),
                board_request(Method::PUT, &uri(cid), Some(bad_body.clone())),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_body}: {body}");
            assert_eq!(
                body["error"],
                "primaryAgentId must be the only field and a UUID"
            );
        }

        // Malformed JSON syntax.
        let mut req = Request::builder()
            .method(Method::PUT)
            .uri(uri(cid))
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(Body::from("{not json"))
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(1)));
        let (status, body) = send(router.clone(), req).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            "primaryAgentId must be the only field and a UUID"
        );

        for unavailable in [pending, terminated] {
            let (status, body) = send(
                router.clone(),
                board_request(
                    Method::PUT,
                    &uri(cid),
                    Some(json!({ "primaryAgentId": unavailable.to_string() })),
                ),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{unavailable}: {body}"
            );
            assert_eq!(
                body["error"],
                "Choose an active, approved agent as your primary."
            );
        }
        assert_eq!(pref_rows(&state, cid, "local-board").await, 0);
    }

    #[tokio::test]
    async fn primary_lock_orders_selection_against_termination() {
        let (_router, state) = local_router().await;
        let company = state
            .store
            .create_company("Alpha", "ALP")
            .await
            .expect("company");
        let cid = company.id;
        let agent = hire(&state, cid, "user-9", false).await;

        let store = &state.store;
        let (selected, _) = tokio::join!(
            store.set_primary_agent(cid, "user-9", agent),
            store.terminate_agent(agent),
        );
        let selected = selected.expect("setter");
        assert!(
            matches!(
                selected,
                SetPrimaryAgent::Applied(_) | SetPrimaryAgent::AgentUnavailable
            ),
            "{selected:?}"
        );
        let pref = store.get_primary_agent(cid, "user-9").await.expect("pref");
        assert_eq!(pref.primary_agent_id, None);
        assert!(pref.initialized);
    }

    #[tokio::test]
    async fn primary_backfill_keeps_first_known_hire() {
        let (_router, state) = local_router().await;
        let pool = state.store.pool();
        sqlx::query("DROP TABLE user_company_preferences")
            .execute(pool)
            .await
            .expect("drop prefs");
        let company = state
            .store
            .create_company("Hist", "HST")
            .await
            .expect("company");
        let cid = company.id;
        let gone = Uuid::new_v4();
        let later = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO activity_log (id, company_id, actor_type, actor_id, action, entity_type, entity_id, agent_id, run_id, details, created_at) \
             VALUES (?, ?, 'user', 'hist-user', 'agent.created', 'agent', ?, ?, NULL, '{}', '2024-01-01T00:00:00Z')",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(cid.to_string())
        .bind(gone.to_string())
        .bind(None::<String>)
        .execute(pool)
        .await
        .expect("explicit hire");
        sqlx::query(
            "INSERT INTO agents (id, company_id, name, role, status, adapter_type, adapter_config, created_by_user_id, created_at, updated_at) \
             VALUES (?, ?, 'Later', 'engineer', 'idle', 'process', '{}', 'hist-user', '2024-02-01T00:00:00Z', '2024-02-01T00:00:00Z')",
        )
        .bind(later.to_string())
        .bind(cid.to_string())
        .execute(pool)
        .await
        .expect("later agent");

        let migration = include_str!("../../paperclip-db/migrations/0073_primary_agent.sql");
        sqlx::query(migration)
            .execute(pool)
            .await
            .expect("backfill");
        let pref = state
            .store
            .get_primary_agent(cid, "hist-user")
            .await
            .expect("pref");
        assert_eq!(pref.primary_agent_id, None);
        assert!(pref.initialized);

        // An explicit later choice survives a replay of the backfill.
        let applied = state
            .store
            .set_primary_agent(cid, "hist-user", later)
            .await
            .expect("select");
        assert!(matches!(applied, SetPrimaryAgent::Applied(_)));
        sqlx::query(migration).execute(pool).await.expect("replay");
        let pref = state
            .store
            .get_primary_agent(cid, "hist-user")
            .await
            .expect("pref");
        assert_eq!(pref.primary_agent_id, Some(later));
        assert!(pref.initialized);
        assert_eq!(pref_rows(&state, cid, "hist-user").await, 1);
    }
}
