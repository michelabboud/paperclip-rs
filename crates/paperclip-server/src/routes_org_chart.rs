//! The company org chart as data (P04): `GET
//! /api/companies/{cid}/org` answers the company's agents as
//! a tree of who reports to whom. Read-only; viewers and
//! same-company agents may read, as in `list_agents`.
//! `org.svg` and `org.png` are the same as a picture (P24).

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_domain::{Agent, AgentStatus};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_agent_avatars::{WAIT, busy};
use crate::services::agent_files::blocking;
use crate::services::org_picture::{Style, chart_png, chart_svg};

/// PNGs that are made at once, as each takes a processor for a while.
const AT_ONCE: usize = 2;
static DRAWS: Semaphore = Semaphore::const_new(AT_ONCE);

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/{cid}/org", get(get_org_chart))
        .route("/api/companies/{cid}/org.svg", get(get_org_svg))
        .route("/api/companies/{cid}/org.png", get(get_org_png))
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

/// Build the chart from `agents` in input order: terminated
/// agents drop out, an agent whose manager is not in the
/// chart becomes top-level, and agents only reachable through
/// a self-report or a loop never appear.
pub(crate) fn org_tree(agents: &[Agent]) -> Vec<Value> {
    let chart: Vec<&Agent> = agents
        .iter()
        .filter(|agent| agent.status != AgentStatus::Terminated)
        .collect();
    let chart_ids: std::collections::HashSet<Uuid> = chart.iter().map(|agent| agent.id).collect();
    fn manager_of(agent: &Agent, chart_ids: &std::collections::HashSet<Uuid>) -> Option<Uuid> {
        agent
            .reports_to
            .filter(|manager| chart_ids.contains(manager))
    }
    fn build(
        chart: &[&Agent],
        chart_ids: &std::collections::HashSet<Uuid>,
        manager: Option<Uuid>,
    ) -> Vec<Value> {
        chart
            .iter()
            .filter(|agent| manager_of(agent, chart_ids) == manager)
            .map(|agent| {
                json!({
                    "id": agent.id.to_string(),
                    "name": agent.name,
                    "role": agent.role.as_str(),
                    "status": agent.status.as_str(),
                    "reports": build(chart, chart_ids, Some(agent.id)),
                })
            })
            .collect()
    }
    build(&chart, &chart_ids, None)
}

/// The agents of a company, for who may read it.
async fn readable_agents(
    state: &AppState,
    actor: &Actor,
    cid: &str,
) -> Result<Vec<Agent>, ApiError> {
    let company_id = Uuid::parse_str(cid).map_err(|_| ApiError::not_found("company not found"))?;
    actor.require_company(company_id)?;
    state.store.get_company(company_id).await?;
    Ok(state.store.list_agents(company_id).await?)
}

async fn get_org_chart(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    let agents = readable_agents(&state, &actor, &cid).await?;
    json_response(StatusCode::OK, Value::Array(org_tree(&agents)))
}

#[derive(Deserialize)]
struct Wanted {
    style: Option<String>,
}

fn picture(kind: &'static str, bytes: Vec<u8>) -> Response {
    let headers = [
        (header::CONTENT_TYPE, kind),
        (header::CACHE_CONTROL, "private, no-store"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        // Somebody may open it as a page.
        (
            header::CONTENT_SECURITY_POLICY,
            "sandbox; default-src 'none'",
        ),
    ];
    (headers, bytes).into_response()
}

/// A picture of these agents, in its turn. None when too many wait.
pub(crate) async fn drawn(
    agents: &[Agent],
    style: Option<&str>,
) -> Result<Option<Vec<u8>>, ApiError> {
    let svg = chart_svg(agents, Style::named(style));
    let Ok(Ok(turn)) = tokio::time::timeout(WAIT, DRAWS.acquire()).await else {
        return Ok(None);
    };
    let png = blocking(move || {
        let _turn = turn;
        chart_png(&svg).ok_or_else(|| ApiError::internal("the org chart was not drawn"))
    });
    png.await.map(Some)
}

async fn get_org_svg(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(wanted): Query<Wanted>,
) -> HandlerResult {
    let agents = readable_agents(&state, &actor, &cid).await?;
    let svg = chart_svg(&agents, Style::named(wanted.style.as_deref()));
    Ok(picture("image/svg+xml", svg.into_bytes()))
}

async fn get_org_png(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(wanted): Query<Wanted>,
) -> HandlerResult {
    let agents = readable_agents(&state, &actor, &cid).await?;
    Ok(match drawn(&agents, wanted.style.as_deref()).await? {
        Some(png) => picture("image/png", png),
        None => busy("Org chart temporarily unavailable"),
    })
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
            "paperclip-org-chart-test-{}-{}",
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

    fn agent_request(method: Method, uri: &str, key: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::empty())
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

    async fn make_agent(router: &Router, cid: &str, name: &str) -> Uuid {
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

    async fn agent_key(router: &Router, agent_id: Uuid) -> String {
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

    async fn set_manager(state: &AppState, agent_id: Uuid, manager: Uuid) {
        sqlx::query("UPDATE agents SET reports_to = ? WHERE id = ?")
            .bind(manager.to_string())
            .bind(agent_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("set manager");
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

    async fn body_of(response: Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    }

    async fn org(router: &Router, cid: &str) -> (StatusCode, Value) {
        send(
            router.clone(),
            board_request(Method::GET, &format!("/api/companies/{cid}/org"), None),
        )
        .await
    }

    fn node_ids(nodes: &[Value]) -> Vec<String> {
        nodes
            .iter()
            .filter_map(|n| n["id"].as_str().map(str::to_owned))
            .collect()
    }

    #[tokio::test]
    async fn an_empty_company_has_an_empty_chart() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "EMP").await;
        let (status, body) = org(&router, &cid).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!([]));
    }

    #[tokio::test]
    async fn reports_nest_under_their_manager() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "NEST").await;
        let ceo = make_agent(&router, &cid, "Ceo").await;
        let ann = make_agent(&router, &cid, "Ann").await;
        let bob = make_agent(&router, &cid, "Bob").await;
        let cid_agent = make_agent(&router, &cid, "Cid").await;
        set_manager(&state, ann, ceo).await;
        set_manager(&state, bob, ceo).await;
        set_manager(&state, cid_agent, ann).await;
        let (status, body) = org(&router, &cid).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let top = body.as_array().expect("top list");
        assert_eq!(node_ids(top), vec![ceo.to_string()]);
        let ceo_node = &top[0];
        let mut keys: Vec<&str> = ceo_node
            .as_object()
            .expect("node object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["id", "name", "reports", "role", "status"]);
        let reports = ceo_node["reports"].as_array().expect("reports");
        assert_eq!(node_ids(reports), vec![ann.to_string(), bob.to_string()]);
        let ann_reports = reports[0]["reports"].as_array().expect("ann reports");
        assert_eq!(node_ids(ann_reports), vec![cid_agent.to_string()]);
        assert_eq!(ann_reports[0]["reports"], json!([]));
    }

    #[tokio::test]
    async fn role_and_status_are_the_stored_text() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "TXT").await;
        let agent = make_agent(&router, &cid, "Worker").await;
        let stored: (String, String) =
            sqlx::query_as("SELECT role, status FROM agents WHERE id = ?")
                .bind(agent.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("stored row");
        let (status, body) = org(&router, &cid).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let node = &body.as_array().expect("list")[0];
        assert_eq!(node["role"], stored.0);
        assert_eq!(node["status"], stored.1);
    }

    #[tokio::test]
    async fn terminated_agents_leave_and_their_reports_move_up() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "TERM").await;
        let ceo = make_agent(&router, &cid, "Ceo").await;
        let ann = make_agent(&router, &cid, "Ann").await;
        let cid_agent = make_agent(&router, &cid, "Cid").await;
        set_manager(&state, ann, ceo).await;
        set_manager(&state, cid_agent, ann).await;
        sqlx::query("UPDATE agents SET status = 'terminated' WHERE id = ?")
            .bind(ann.to_string())
            .execute(state.store.pool())
            .await
            .expect("terminate");
        let (status, body) = org(&router, &cid).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let top = body.as_array().expect("top");
        assert_eq!(node_ids(top), vec![ceo.to_string(), cid_agent.to_string()]);
    }

    #[tokio::test]
    async fn a_manager_in_another_company_counts_as_none() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "OWN").await;
        let other = create_company(&router, "FOR").await;
        let ann = make_agent(&router, &cid, "Ann").await;
        let outsider = make_agent(&router, &other, "Outsider").await;
        set_manager(&state, ann, outsider).await;
        let (status, body) = org(&router, &cid).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            node_ids(body.as_array().expect("top")),
            vec![ann.to_string()]
        );
    }

    #[tokio::test]
    async fn self_reports_and_loops_are_left_out() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "LOOP").await;
        let ceo = make_agent(&router, &cid, "Ceo").await;
        let dan = make_agent(&router, &cid, "Dan").await;
        let eve = make_agent(&router, &cid, "Eve").await;
        let fay = make_agent(&router, &cid, "Fay").await;
        set_manager(&state, dan, dan).await;
        set_manager(&state, eve, fay).await;
        set_manager(&state, fay, eve).await;
        let (status, body) = org(&router, &cid).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            node_ids(body.as_array().expect("top")),
            vec![ceo.to_string()]
        );
    }

    #[tokio::test]
    async fn org_tree_is_deterministic() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "DET").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let ceo = make_agent(&router, &cid, "Ceo").await;
        let ann = make_agent(&router, &cid, "Ann").await;
        set_manager(&state, ann, ceo).await;
        let agents = state.store.list_agents(company_id).await.expect("agents");
        let first = org_tree(&agents);
        let second = org_tree(&agents);
        assert_eq!(first, second);
        let (status, body) = org(&router, &cid).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, Value::Array(first));
    }

    #[tokio::test]
    async fn viewers_and_agents_of_the_company_may_read() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "READ").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let agent = make_agent(&router, &cid, "Worker").await;
        let viewer = session_board(Uuid::new_v4(), vec![company_id]);
        let response = get_org_chart(State(state.clone()), viewer, Path(cid.clone()))
            .await
            .expect("viewer reads");
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_of(response).await;
        assert_eq!(body.as_array().expect("list").len(), 1);

        let key = agent_key(&router, agent).await;
        let (status, body) = send(
            router.clone(),
            agent_request(Method::GET, &format!("/api/companies/{cid}/org"), &key),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn the_chart_is_a_picture_too() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "PIC").await;
        let ceo = make_agent(&router, &cid, "Ceo").await;
        let ann = make_agent(&router, &cid, "<b>Ann").await;
        set_manager(&state, ann, ceo).await;
        let get = async |file: &str| {
            let uri = format!("/api/companies/{cid}/{file}");
            let sent = board_request(Method::GET, &uri, None);
            let answer = router.clone().oneshot(sent).await.expect("answer");
            assert_eq!(answer.status(), StatusCode::OK, "{file}");
            let policy = &answer.headers()["content-security-policy"];
            assert!(policy.to_str().expect("policy").starts_with("sandbox"));
            let kind = answer.headers()["content-type"].clone();
            let bytes = axum::body::to_bytes(answer.into_body(), usize::MAX).await;
            (kind, bytes.expect("body"))
        };
        let (kind, usual) = get("org.svg").await;
        assert_eq!(kind, "image/svg+xml");
        let text = String::from_utf8(usual.to_vec()).expect("text");
        assert!(text.contains("&lt;b&gt;Ann"), "{text}");
        assert_eq!(get("org.svg?style=warmth").await.1, usual);
        assert_eq!(get("org.svg?style=none").await.1, usual);
        assert_ne!(get("org.svg?style=nebula").await.1, usual);
        let (kind, png) = get("org.png?style=circuit").await;
        assert_eq!(kind, "image/png");
        assert!(png.starts_with(b"\x89PNG"));
    }

    #[tokio::test]
    async fn others_are_refused() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "REF").await;
        let other = create_company(&router, "OTH").await;
        let other_agent = make_agent(&router, &other, "Outsider").await;
        let other_key = agent_key(&router, other_agent).await;
        for file in ["org", "org.svg", "org.png"] {
            let uri = format!("/api/companies/{cid}/{file}");
            let (status, _) = send(router.clone(), anonymous_request(Method::GET, &uri)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);

            let sent = agent_request(Method::GET, &uri, &other_key);
            let (status, _) = send(router.clone(), sent).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }

        let unknown = Uuid::new_v4().to_string();
        let (status, _) = org(&router, &unknown).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, body) = org(&router, "not-a-uuid").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "company not found");
    }
}
