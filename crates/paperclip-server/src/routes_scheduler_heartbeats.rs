//! Scheduler heartbeat overview (P20): for instance
//! administrators, every agent's heartbeat schedule across all
//! companies in one list.
//!
//! Dependency note (plan P20): no timer wakes agents from
//! `runtime_config.heartbeat.intervalSec` yet and nothing
//! updates `agents.last_heartbeat_at`, so `schedulerActive`
//! describes the configured policy, not a live timer. Do not
//! expose this route to operators as a live scheduler view
//! until timed heartbeat wakeups land.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::SchedulerHeartbeatAgentRow;
use paperclip_domain::AgentStatus;
use serde::Serialize;
use serde_json::{Number, Value};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::services::skill_publish::normalize_agent_url_key;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route(
        "/api/instance/scheduler-heartbeats",
        get(list_scheduler_heartbeats),
    )
}

type HandlerResult = Result<Response, ApiError>;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SchedulerHeartbeatItem {
    id: Uuid,
    company_id: Uuid,
    company_name: String,
    company_issue_prefix: String,
    agent_name: String,
    agent_url_key: String,
    role: String,
    title: Option<String>,
    status: String,
    adapter_type: String,
    interval_sec: Number,
    heartbeat_enabled: bool,
    scheduler_active: bool,
    #[serde(with = "paperclip_domain::rfc3339_opt")]
    last_heartbeat_at: Option<OffsetDateTime>,
}

/// Parse `runtime_config.heartbeat` into `(enabled, interval_sec)`
/// (plan P20 policy parsing): booleans, 1/0 numbers, and
/// trimmed/lowercased string tokens; interval accepts finite
/// numbers and numeric strings, clamps non-positive to 0.
pub(crate) fn parse_scheduler_heartbeat_policy(runtime_config: &Value) -> (bool, f64) {
    let heartbeat = runtime_config
        .as_object()
        .and_then(|root| root.get("heartbeat"))
        .and_then(Value::as_object);
    let Some(heartbeat) = heartbeat else {
        return (false, 0.0);
    };
    let enabled = match heartbeat.get("enabled") {
        Some(Value::Bool(value)) => Some(*value),
        Some(Value::Number(number)) => match number.as_f64() {
            Some(1.0) => Some(true),
            Some(0.0) => Some(false),
            _ => None,
        },
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Some(true),
            "false" | "0" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
    .unwrap_or(false);
    let interval_sec = match heartbeat.get("intervalSec") {
        Some(Value::Number(number)) => number.as_f64().filter(|value| value.is_finite()),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Some(0.0)
            } else {
                trimmed
                    .parse::<f64>()
                    .ok()
                    .filter(|value| value.is_finite())
            }
        }
        _ => None,
    }
    .unwrap_or(0.0);
    let interval_sec = if interval_sec <= 0.0 {
        0.0
    } else {
        interval_sec
    };
    (enabled, interval_sec)
}

/// Format a finite interval as a JSON number: integer when the
/// value is whole (or zero), else the f64 form.
fn interval_number(value: f64) -> Number {
    if value == 0.0 || (value.fract() == 0.0 && value <= i64::MAX as f64) {
        Number::from(value as i64)
    } else {
        Number::from_f64(value).unwrap_or_else(|| Number::from(0))
    }
}

fn scheduler_heartbeat_item(row: &SchedulerHeartbeatAgentRow) -> SchedulerHeartbeatItem {
    let (heartbeat_enabled, interval_sec) = parse_scheduler_heartbeat_policy(&row.runtime_config);
    let eligible = !matches!(
        row.status,
        AgentStatus::Paused | AgentStatus::Terminated | AgentStatus::PendingApproval
    );
    SchedulerHeartbeatItem {
        id: row.id,
        company_id: row.company_id,
        company_name: row.company_name.clone(),
        company_issue_prefix: row.company_issue_prefix.clone(),
        agent_name: row.agent_name.clone(),
        agent_url_key: normalize_agent_url_key(&row.agent_name)
            .or_else(|| normalize_agent_url_key(&row.id.to_string()))
            .unwrap_or_else(|| "agent".to_owned()),
        role: row.role.as_str().to_owned(),
        title: row.title.clone(),
        status: row.status.as_str().to_owned(),
        adapter_type: row.adapter_type.as_str().to_owned(),
        interval_sec: interval_number(interval_sec),
        heartbeat_enabled,
        scheduler_active: eligible && heartbeat_enabled && interval_sec > 0.0,
        last_heartbeat_at: row.last_heartbeat_at,
    }
}

async fn list_scheduler_heartbeats(State(state): State<AppState>, actor: Actor) -> HandlerResult {
    actor.require_instance_admin()?;
    let rows = state
        .store
        .list_scheduler_heartbeat_agents()
        .await
        .map_err(ApiError::from)?;
    let mut items: Vec<SchedulerHeartbeatItem> = Vec::with_capacity(rows.len());
    for row in &rows {
        if matches!(
            row.status,
            AgentStatus::Paused | AgentStatus::Terminated | AgentStatus::PendingApproval
        ) {
            continue;
        }
        items.push(scheduler_heartbeat_item(row));
    }
    items.sort_by(|left, right| {
        right
            .scheduler_active
            .cmp(&left.scheduler_active)
            .then_with(|| left.company_name.cmp(&right.company_name))
            .then_with(|| left.agent_name.cmp(&right.agent_name))
            .then_with(|| left.id.cmp(&right.id))
    });
    let value =
        serde_json::to_value(&items).map_err(|error| ApiError::internal(error.to_string()))?;
    Ok((StatusCode::OK, Json(value)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_core;
    use paperclip_db::Store;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use serde_json::json;
    use tower::ServiceExt;

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-scheduler-heartbeats-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn setup() -> (Router, AppState) {
        let store = Store::connect_memory().await.expect("memory store");
        let state = AppState::new(store, local_config());
        let router = Router::new()
            .merge(routes_core::routes())
            .merge(routes())
            .with_state(state.clone());
        (router, state)
    }

    fn peer() -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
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
        req.extensions_mut().insert(ConnectInfo(peer()));
        req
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

    fn local_board() -> Actor {
        Actor::Board {
            user_id: Uuid::nil(),
            source: BoardSource::LocalImplicit,
            company_scope: None,
            instance_admin: false,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn session_board(
        user_id: Uuid,
        memberships: Vec<Uuid>,
        read_only_companies: Vec<Uuid>,
        instance_admin: bool,
    ) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin,
            memberships,
            read_only_companies,
            read_only: false,
            restricted_key: false,
        }
    }

    fn agent_actor(agent_id: Uuid, company_id: Uuid) -> Actor {
        Actor::Agent {
            agent_id,
            company_id,
            responsible_user_id: "local-board".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        }
    }

    async fn call(state: &AppState, actor: Actor) -> (StatusCode, Value) {
        finish(list_scheduler_heartbeats(State(state.clone()), actor).await).await
    }

    async fn create_company(router: &Router, name: &str, prefix: &str) -> Uuid {
        let (status, company) = send(
            router.clone(),
            board_request(
                Method::POST,
                "/api/companies",
                Some(json!({ "name": name, "issuePrefix": prefix })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{company}");
        Uuid::parse_str(company["id"].as_str().expect("company id")).expect("uuid")
    }

    async fn make_agent(router: &Router, cid: Uuid, name: &str) -> Uuid {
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
        Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid")
    }

    async fn set_runtime_config(state: &AppState, agent_id: Uuid, config: &Value) {
        sqlx::query("UPDATE agents SET runtime_config = ? WHERE id = ?")
            .bind(config.to_string())
            .bind(agent_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("set runtime_config");
    }

    async fn set_status(state: &AppState, agent_id: Uuid, status: &str) {
        sqlx::query("UPDATE agents SET status = ? WHERE id = ?")
            .bind(status)
            .bind(agent_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("set status");
    }

    fn item_by_id(list: &[Value], id: Uuid) -> &Value {
        list.iter()
            .find(|item| item["id"] == id.to_string())
            .unwrap_or_else(|| panic!("agent {id} missing from {list:?}"))
    }

    #[tokio::test]
    async fn empty_instance_returns_empty_list() {
        let (_router, state) = setup().await;
        let (status, body) = call(&state, local_board()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!([]));
    }

    #[tokio::test]
    async fn item_shape_and_null_optional_fields() {
        let (router, state) = setup().await;
        let company_id = create_company(&router, "AlphaCo", "ALP").await;
        let agent_id = make_agent(&router, company_id, "!!!").await;
        set_runtime_config(
            &state,
            agent_id,
            &json!({ "heartbeat": { "enabled": true, "intervalSec": 60 } }),
        )
        .await;

        let (status, body) = call(&state, local_board()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let list = body.as_array().expect("array");
        assert_eq!(list.len(), 1);
        let item = &list[0];
        assert_eq!(item.as_object().expect("object").len(), 14, "{item}");
        assert_eq!(item["title"], Value::Null);
        assert_eq!(item["lastHeartbeatAt"], Value::Null);
        assert_eq!(item["companyName"], "AlphaCo");
        assert_eq!(item["companyIssuePrefix"], "ALP");
        assert_eq!(item["intervalSec"], 60);
        assert_eq!(item["heartbeatEnabled"], true);
        assert_eq!(item["schedulerActive"], true);
        // "!!!" has no URL-key characters: falls back to the
        // normalized UUID, then "agent".
        assert_eq!(
            item["agentUrlKey"],
            normalize_agent_url_key(&agent_id.to_string()).unwrap_or_else(|| "agent".to_owned())
        );

        sqlx::query("UPDATE agents SET last_heartbeat_at = ? WHERE id = ?")
            .bind("2026-12-01T12:00:00.000Z")
            .bind(agent_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("set last heartbeat");
        let (status, body) = call(&state, local_board()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body[0]["lastHeartbeatAt"], "2026-12-01T12:00:00Z");
    }

    #[tokio::test]
    async fn policy_parsing_handles_strings_booleans_and_bad_values() {
        let (router, state) = setup().await;
        let company_id = create_company(&router, "AlphaCo", "ALP").await;
        let agent_id = make_agent(&router, company_id, "Worker").await;

        let cases: Vec<(Value, bool, Value, bool)> = vec![
            (
                json!({ "heartbeat": { "enabled": "on", "intervalSec": 30 } }),
                true,
                json!(30),
                true,
            ),
            (
                json!({ "heartbeat": { "enabled": "yes", "intervalSec": 30 } }),
                true,
                json!(30),
                true,
            ),
            (
                json!({ "heartbeat": { "enabled": "1", "intervalSec": 30 } }),
                true,
                json!(30),
                true,
            ),
            (
                json!({ "heartbeat": { "enabled": 1, "intervalSec": 30 } }),
                true,
                json!(30),
                true,
            ),
            (
                json!({ "heartbeat": { "enabled": true, "intervalSec": " 120 " } }),
                true,
                json!(120),
                true,
            ),
            (
                json!({ "heartbeat": { "enabled": true, "intervalSec": 15.5 } }),
                true,
                json!(15.5),
                true,
            ),
            (
                json!({ "heartbeat": { "enabled": "off", "intervalSec": 30 } }),
                false,
                json!(30),
                false,
            ),
            (
                json!({ "heartbeat": { "enabled": "0", "intervalSec": 30 } }),
                false,
                json!(30),
                false,
            ),
            (
                json!({ "heartbeat": { "enabled": 2, "intervalSec": 30 } }),
                false,
                json!(30),
                false,
            ),
            (
                json!({ "heartbeat": { "enabled": true, "intervalSec": "-5" } }),
                true,
                json!(0),
                false,
            ),
            (
                json!({ "heartbeat": { "enabled": true, "intervalSec": "abc" } }),
                true,
                json!(0),
                false,
            ),
            (
                json!({ "heartbeat": { "enabled": true, "intervalSec": "inf" } }),
                true,
                json!(0),
                false,
            ),
            (
                json!({ "heartbeat": { "enabled": true, "intervalSec": "" } }),
                true,
                json!(0),
                false,
            ),
            (
                json!({ "heartbeat": { "enabled": true, "intervalSec": null } }),
                true,
                json!(0),
                false,
            ),
            (
                json!({ "heartbeat": { "enabled": true, "intervalSec": 0 } }),
                true,
                json!(0),
                false,
            ),
            (json!({ "heartbeat": "soon" }), false, json!(0), false),
            (json!({}), false, json!(0), false),
        ];
        for (config, enabled, interval, active) in cases {
            set_runtime_config(&state, agent_id, &config).await;
            let (status, body) = call(&state, local_board()).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let item = item_by_id(body.as_array().expect("array"), agent_id);
            assert_eq!(item["heartbeatEnabled"], enabled, "{config} -> {item}");
            assert_eq!(item["intervalSec"], interval, "{config} -> {item}");
            assert_eq!(item["schedulerActive"], active, "{config} -> {item}");
        }
    }

    #[tokio::test]
    async fn excludes_paused_terminated_and_pending_approval_agents() {
        let (router, state) = setup().await;
        let company_id = create_company(&router, "AlphaCo", "ALP").await;
        let active_policy = json!({ "heartbeat": { "enabled": true, "intervalSec": 60 } });
        let mut included = Vec::new();
        for status in ["idle", "active", "running", "error"] {
            let id = make_agent(&router, company_id, &format!("agent-{status}")).await;
            set_runtime_config(&state, id, &active_policy).await;
            set_status(&state, id, status).await;
            included.push(id);
        }
        for status in ["paused", "terminated", "pending_approval"] {
            let id = make_agent(&router, company_id, &format!("agent-{status}")).await;
            set_runtime_config(&state, id, &active_policy).await;
            set_status(&state, id, status).await;
        }
        let (status, body) = call(&state, local_board()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let ids: Vec<&str> = body
            .as_array()
            .expect("array")
            .iter()
            .map(|item| item["id"].as_str().expect("id"))
            .collect();
        assert_eq!(ids.len(), included.len(), "{body}");
        for id in &included {
            assert!(ids.contains(&id.to_string().as_str()), "{body}");
        }
    }

    #[tokio::test]
    async fn sorts_active_first_then_company_name_then_agent_name() {
        let (router, state) = setup().await;
        let alpha = create_company(&router, "AlphaCo", "ALP").await;
        let beta = create_company(&router, "BetaCo", "BET").await;
        let on = json!({ "heartbeat": { "enabled": true, "intervalSec": 60 } });
        let off = json!({ "heartbeat": { "enabled": false, "intervalSec": 60 } });
        let beta_agent = make_agent(&router, beta, "alpha").await;
        let alpha_zeta = make_agent(&router, alpha, "zeta").await;
        let alpha_beta = make_agent(&router, alpha, "beta").await;
        set_runtime_config(&state, beta_agent, &on).await;
        set_runtime_config(&state, alpha_zeta, &on).await;
        set_runtime_config(&state, alpha_beta, &off).await;

        let (status, body) = call(&state, local_board()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let ids: Vec<String> = body
            .as_array()
            .expect("array")
            .iter()
            .map(|item| item["id"].as_str().expect("id").to_owned())
            .collect();
        assert_eq!(
            ids,
            [
                alpha_zeta.to_string(),
                beta_agent.to_string(),
                alpha_beta.to_string()
            ],
            "{body}"
        );
    }

    #[tokio::test]
    async fn spans_all_companies_for_admin_and_local_board() {
        let (router, state) = setup().await;
        let alpha = create_company(&router, "AlphaCo", "ALP").await;
        let beta = create_company(&router, "BetaCo", "BET").await;
        make_agent(&router, alpha, "one").await;
        make_agent(&router, beta, "two").await;

        let admin = session_board(Uuid::new_v4(), vec![], vec![], true);
        for actor in [admin, local_board()] {
            let (status, body) = call(&state, actor).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let companies: Vec<&str> = body
                .as_array()
                .expect("array")
                .iter()
                .map(|item| item["companyName"].as_str().expect("company"))
                .collect();
            assert!(companies.contains(&"AlphaCo"), "{body}");
            assert!(companies.contains(&"BetaCo"), "{body}");
        }
    }

    #[tokio::test]
    async fn repeated_calls_return_identical_results() {
        let (router, state) = setup().await;
        let company_id = create_company(&router, "AlphaCo", "ALP").await;
        let agent_id = make_agent(&router, company_id, "Worker").await;
        set_runtime_config(
            &state,
            agent_id,
            &json!({ "heartbeat": { "enabled": true, "intervalSec": 45 } }),
        )
        .await;
        let (status1, body1) = call(&state, local_board()).await;
        let (status2, body2) = call(&state, local_board()).await;
        assert_eq!(status1, StatusCode::OK);
        assert_eq!(status2, StatusCode::OK);
        assert_eq!(body1, body2);
    }

    #[tokio::test]
    async fn refused_callers_receive_401_or_403() {
        let (router, state) = setup().await;
        let company_a = create_company(&router, "AlphaCo", "ALP").await;
        let company_b = create_company(&router, "BetaCo", "BET").await;
        let agent_a = make_agent(&router, company_a, "one").await;
        let agent_b = make_agent(&router, company_b, "two").await;

        let (status, body) = call(&state, Actor::None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "authentication required");

        for actor in [
            agent_actor(agent_a, company_a),
            agent_actor(agent_b, company_b),
        ] {
            let (status, body) = call(&state, actor).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert_eq!(body["error"], "board access required");
        }

        let scoped_key = Actor::Board {
            user_id: Uuid::new_v4(),
            source: BoardSource::BoardKey,
            company_scope: Some(company_a),
            instance_admin: false,
            memberships: vec![company_a],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        };
        for actor in [
            session_board(Uuid::new_v4(), vec![company_a], vec![company_a], false),
            session_board(Uuid::new_v4(), vec![company_a], vec![], false),
            session_board(Uuid::new_v4(), vec![], vec![], false),
            scoped_key,
        ] {
            let (status, body) = call(&state, actor).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert_eq!(body["error"], "Instance admin required");
        }
    }
}
