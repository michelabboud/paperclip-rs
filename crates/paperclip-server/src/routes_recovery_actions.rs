//! Issue recovery-action reads (W2-42):
//! `GET /api/issues/{id}/recovery-actions` over the
//! `issue_recovery_actions` store rows (migration 0075).
//!
//! Two shapes: the default branch returns `{active, actions}`
//! with the active row first followed by retained holds; the
//! inspect branch (`inspectSourceRunId`, optionally with
//! `inspectSourceActionId`) returns the rows recorded for one
//! source run. Gate order is 401 (no actor) → 404 (bad or
//! missing issue id) → company fence (`require_company`):
//! cross-company reads answer 404, board viewers 403 — the
//! house divergence from TS `assertIssueReadAllowed`, shared
//! with the other issue reads.
//!
//! Deferred loudly (W2-42b, after W2-40 execution workspaces):
//! the POST resolve route and the six workspace POSTs, the
//! `inspectWorkspaceSource` projection (`sourceInspection` key
//! omitted), TS's read-time active revalidation sweep (the
//! active row is read as stored), `nativeRunActivity` in the
//! projection, pg_notify side effects, and the aux tables
//! `issue_recovery_full_passes` / `issue_recovery_deferrals`.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::StoreError;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route(
        "/api/issues/{id}/recovery-actions",
        get(list_recovery_actions),
    )
}

type HandlerResult = Result<Response, ApiError>;

async fn list_recovery_actions(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let issue_id =
        Uuid::parse_str(raw_id.trim()).map_err(|_| ApiError::not_found("Issue not found"))?;
    let issue = state
        .store
        .get_issue(issue_id)
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => ApiError::not_found("Issue not found"),
            other => ApiError::from(other),
        })?;
    if !crate::services::authorization::issue_readable(&state.store, &actor, &issue).await? {
        return Err(ApiError::not_found("Issue not found"));
    }
    let company_id = issue.company_id;
    actor.require_company(company_id)?;

    let store = &state.store;
    if query.contains_key("inspectSourceRunId") || query.contains_key("inspectSourceActionId") {
        let run_id = query
            .get("inspectSourceRunId")
            .and_then(|raw| Uuid::parse_str(raw.trim()).ok());
        let action_id = query
            .get("inspectSourceActionId")
            .map(|raw| Uuid::parse_str(raw.trim()).ok());
        let (Some(run_id), action_id) = (run_id, action_id) else {
            return Err(ApiError::bad_request(
                "A valid source run and optional recovery action are required.",
            ));
        };
        let action_id = match action_id {
            None => None,
            Some(Some(id)) => Some(id),
            Some(None) => {
                return Err(ApiError::bad_request(
                    "A valid source run and optional recovery action are required.",
                ));
            }
        };
        let rows = store
            .list_recovery_actions_by_source_run(company_id, issue_id, run_id, action_id)
            .await?;
        if action_id.is_some() && rows.is_empty() {
            return Err(ApiError::not_found("Recovery source not found."));
        }
        let active = rows
            .iter()
            .find(|row| matches!(row["status"].as_str(), Some("active") | Some("escalated")))
            .cloned();
        return Ok((
            StatusCode::OK,
            Json(json!({ "active": active, "actions": rows })),
        )
            .into_response());
    }

    let active = store
        .get_active_recovery_action(company_id, issue_id)
        .await?;
    let holds = store
        .list_recovery_actions_for_issue(company_id, issue_id)
        .await?;
    let active_id = active
        .as_ref()
        .and_then(|row| row["id"].as_str().map(ToOwned::to_owned));
    let mut actions: Vec<Value> = Vec::new();
    if let Some(row) = &active {
        actions.push(row.clone());
    }
    for hold in holds {
        if active_id.as_deref() != hold["id"].as_str() {
            actions.push(hold);
        }
    }
    Ok((
        StatusCode::OK,
        Json(json!({ "active": active, "actions": actions })),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_core;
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
            "paperclip-recovery-actions-route-test-{}-{}",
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

    fn uri(issue_id: Uuid) -> String {
        format!("/api/issues/{issue_id}/recovery-actions")
    }

    async fn seed_issue(state: &AppState, prefix: &str) -> (Uuid, Uuid) {
        let company = state
            .store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .expect("create company");
        let issue = state
            .store
            .create_issue(
                company.id,
                paperclip_db::NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: "Stuck".to_owned(),
                    description: None,
                    priority: paperclip_domain::IssuePriority::Medium,
                    assignee_agent_id: None,
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("create issue");
        (company.id, issue.id)
    }

    async fn seed_hold_row(state: &AppState, company_id: Uuid, issue_id: Uuid) -> Uuid {
        let id = Uuid::now_v7();
        let stamp = "2026-06-01T12:00:00.000Z";
        sqlx::query(
            "INSERT INTO issue_recovery_actions (id, company_id, source_issue_id, kind, \
             status, owner_type, cause, fingerprint, evidence, next_action, attempt_count, \
             outcome, resolution_note, resolved_at, created_at, updated_at) \
             VALUES (?, ?, ?, 'stranded_assigned_issue', 'resolved', 'agent', \
             'uncertain_provider_action', 'fp-hold', '{}', 'Seeded hold', 1, 'blocked', \
             'note', ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(stamp)
        .bind(stamp)
        .bind(stamp)
        .execute(state.store.pool())
        .await
        .expect("seed hold row");
        id
    }

    fn upsert_input(
        company_id: Uuid,
        issue_id: Uuid,
        run_id: Uuid,
    ) -> paperclip_db::UpsertIssueRecoveryAction {
        paperclip_db::UpsertIssueRecoveryAction {
            company_id,
            source_issue_id: issue_id,
            recovery_issue_id: None,
            kind: "stranded_assigned_issue".to_owned(),
            owner_type: None,
            owner_agent_id: None,
            owner_user_id: None,
            previous_owner_agent_id: None,
            return_owner_agent_id: None,
            cause: "test_cause".to_owned(),
            fingerprint: "fp-1".to_owned(),
            evidence: Some(json!({ "runId": run_id.to_string() })),
            evidence_on_create: None,
            next_action: "Manual review".to_owned(),
            wake_policy: None,
            monitor_policy: None,
            max_attempts: None,
            timeout_at: None,
            last_attempt_at: None,
            attempt_count: None,
            supersede_on_identity_change: false,
            create_only: false,
            preserve_existing_owner: false,
        }
    }

    #[tokio::test]
    async fn default_shape_active_first_then_holds() {
        let (router, state) = local_router().await;
        let (cid, issue_id) = seed_issue(&state, "RA").await;
        let run_id = Uuid::new_v4();
        let active = state
            .store
            .upsert_source_scoped_recovery_action(&upsert_input(cid, issue_id, run_id))
            .await
            .expect("upsert");
        let hold_id = seed_hold_row(&state, cid, issue_id).await;

        let (status, body) = send(router, board_request(Method::GET, &uri(issue_id), None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["active"]["id"], active["id"]);
        let actions = body["actions"].as_array().expect("actions array");
        assert_eq!(actions.len(), 2, "{body}");
        assert_eq!(actions[0]["id"], active["id"]);
        assert_eq!(actions[1]["id"], hold_id.to_string());
    }

    #[tokio::test]
    async fn inspect_branch_and_action_404() {
        let (router, state) = local_router().await;
        let (cid, issue_id) = seed_issue(&state, "RB").await;
        let run_id = Uuid::new_v4();
        let saved = state
            .store
            .upsert_source_scoped_recovery_action(&upsert_input(cid, issue_id, run_id))
            .await
            .expect("upsert");
        let action_id = saved["id"].as_str().expect("action id").to_owned();

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{}?inspectSourceRunId={run_id}", uri(issue_id)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["active"]["id"], action_id);
        assert_eq!(body["actions"].as_array().expect("actions").len(), 1);

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!(
                    "{}?inspectSourceRunId={run_id}&inspectSourceActionId={action_id}",
                    uri(issue_id)
                ),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["actions"].as_array().expect("actions").len(), 1);

        let (status, body) = send(
            router,
            board_request(
                Method::GET,
                &format!(
                    "{}?inspectSourceRunId={run_id}&inspectSourceActionId={}",
                    uri(issue_id),
                    Uuid::new_v4()
                ),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Recovery source not found.");
    }

    #[tokio::test]
    async fn bad_inspect_uuids_answer_400() {
        let (router, state) = local_router().await;
        let (_, issue_id) = seed_issue(&state, "RC").await;
        for suffix in [
            "?inspectSourceRunId=nope".to_owned(),
            "?inspectSourceActionId=nope".to_owned(),
            format!(
                "?inspectSourceRunId={}&inspectSourceActionId=nope",
                Uuid::new_v4()
            ),
        ] {
            let (status, body) = send(
                router.clone(),
                board_request(Method::GET, &format!("{}{suffix}", uri(issue_id)), None),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{suffix}: {body}");
            assert_eq!(
                body["error"],
                "A valid source run and optional recovery action are required."
            );
        }
    }

    #[tokio::test]
    async fn gate_matrix() {
        let (router, state) = local_router().await;
        let (cid, issue_id) = seed_issue(&state, "RD").await;
        let (foreign_cid, _) = seed_issue(&state, "RE").await;

        let (status, body) = send(
            router.clone(),
            anonymous_request(Method::GET, &uri(issue_id)),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "authentication required");

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, "/api/issues/nope/recovery-actions", None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Issue not found");

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &uri(Uuid::new_v4()), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Issue not found");

        let own_key = agent_key(&router, cid).await;
        let (status, body) = send(
            router.clone(),
            agent_request(Method::GET, &uri(issue_id), &own_key, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let foreign_key = agent_key(&router, foreign_cid).await;
        let (status, body) = send(
            router.clone(),
            agent_request(Method::GET, &uri(issue_id), &foreign_key, None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        let viewer = Actor::Board {
            user_id: Uuid::new_v4(),
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![cid],
            read_only_companies: vec![cid],
            read_only: true,
            restricted_key: false,
        };
        let result = list_recovery_actions(
            State(state.clone()),
            viewer,
            Path(issue_id.to_string()),
            Query(HashMap::new()),
        )
        .await;
        let err = result.expect_err("viewer refused");
        assert_eq!(err.status(), StatusCode::FORBIDDEN);
    }
}
