//! Agent project access (W3-05):
//! `GET/POST /api/agents/{id}/project-access` — additive grants
//! into `agents.permissions.authorizationPolicy.trustBoundary.projectIds`
//! (parity-in-place JSON; the coordinator anchor's
//! `project_access_members` table is the separate privacy system
//! and is never touched here).
//!
//! **INERTNESS NOTICE (loud, deliberate):** stored grants do NOT
//! yet widen or narrow anything. The low-trust evaluator
//! (boundary intersection in `decide`, workspace denial +
//! persistence/presentation, retained-boundary runs, importer
//! remap, retention notify) is the named follow-up **W3-05e**.
//! Until it lands this endpoint writes substrate only. See
//! `docs/plans/parity/w3-05-agent-project-access.md`.
//!
//! Frozen divergences: house `require_board` bodies (no TS coded
//! board body), house `agents:create` 403 (no dynamic
//! `decision.explanation`), viewer POST gets the house permission
//! 403, non-UUID id masks to 404, request UUIDs accept any
//! parseable form (Rust ids are v7).

use std::collections::HashSet;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::{AddProjectAccessOutcome, TrustPolicyParse, parse_trust_policy};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::routes_access::{assert_company_permission, permission_held};
use crate::services::authorization::{DecideAction, DecideActor, DecideResource, decide};

const AGENT_NOT_FOUND: &str = "Agent not found";
const PROJECT_UNAVAILABLE: &str = "A selected project is unavailable";
const PENDING_MESSAGE: &str =
    "Pending approval agent permissions cannot be changed before board approval";
const REVIEW_MESSAGE: &str = "The agent’s trust settings need review before adding project access.";
const CHANGED_MESSAGE: &str =
    "The agent’s trust settings changed. Refresh before adding project access.";

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route(
        "/api/agents/{id}/project-access",
        get(get_project_access).post(add_project_access),
    )
}

fn validation_response(details: Vec<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": "Validation error", "details": details })),
    )
        .into_response()
}

fn masked_company_error(err: ApiError) -> ApiError {
    match err {
        ApiError::NotFound(_) => ApiError::not_found(AGENT_NOT_FOUND),
        other => other,
    }
}

/// Strict add-body validator: `{projectIds: uuid[1..=100]}` only.
/// Runs before any auth assert (TS parity pin).
fn validate_add_body(body: &Value) -> Result<Vec<String>, Vec<String>> {
    let Some(object) = body.as_object() else {
        return Err(vec!["body must be an object".to_owned()]);
    };
    let mut details = Vec::new();
    for key in object.keys() {
        if key != "projectIds" {
            details.push(format!("Unrecognized key: {key}"));
        }
    }
    let mut ids = Vec::new();
    match object.get("projectIds") {
        None => details.push("projectIds is required".to_owned()),
        Some(Value::Array(items)) => {
            if items.is_empty() || items.len() > 100 {
                details.push("projectIds must contain between 1 and 100 entries".to_owned());
            }
            for item in items {
                match item.as_str() {
                    Some(text) if Uuid::parse_str(text).is_ok() => ids.push(text.to_owned()),
                    _ => details.push("projectIds entries must be UUIDs".to_owned()),
                }
            }
        }
        Some(_) => details.push("projectIds must be an array".to_owned()),
    }
    if details.is_empty() {
        Ok(ids)
    } else {
        Err(details)
    }
}

async fn load_state(
    state: &AppState,
    raw_id: &str,
) -> Result<paperclip_db::AgentInteractionState, ApiError> {
    // No UUID validation in TS; unparseable ids miss the lookup and
    // mask to the same 404 (frozen decision 1).
    let Some(agent_id) = Uuid::parse_str(raw_id).ok() else {
        return Err(ApiError::not_found(AGENT_NOT_FOUND));
    };
    state
        .store
        .get_agent_interaction_state(agent_id)
        .await?
        .ok_or_else(|| ApiError::not_found(AGENT_NOT_FOUND))
}

/// Stored view for GET: unparseable policy (or invalid JSON text)
/// reads as no boundary (TS read tolerance).
fn stored_view(raw: &str) -> Option<TrustPolicyParse> {
    let parsed: Value = serde_json::from_str(raw).ok()?;
    parse_trust_policy(&parsed)
}

fn top_preset_is_low_trust(raw: &str) -> bool {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|value| {
            value
                .as_object()
                .and_then(|obj| obj.get("trustPreset"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .as_deref()
        == Some("low_trust_review")
}

async fn get_project_access(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
) -> Result<Response, ApiError> {
    actor.require_board()?;
    let loaded = load_state(&state, &raw_id).await?;
    actor
        .require_company(loaded.company_id)
        .map_err(masked_company_error)?;
    let view = stored_view(&loaded.permissions);
    let project_ids: Vec<String> = view
        .as_ref()
        .map(|parsed| parsed.project_ids.clone())
        .unwrap_or_default();
    let boundary_matches = match &view {
        Some(parsed) => parsed
            .boundary_company_id
            .as_deref()
            .is_none_or(|bc| bc == loaded.company_id.to_string()),
        None => false,
    };
    let can_manage = view.is_some()
        && boundary_matches
        && loaded.status != "pending_approval"
        && top_preset_is_low_trust(&loaded.permissions)
        && permission_held(&state, &actor, loaded.company_id, "agents:create").await?;
    Ok(Json(json!({
        "projectIds": project_ids,
        "canManage": can_manage,
    }))
    .into_response())
}

/// `project:read` decidability for a board actor (privacy overlay
/// included via the ported decide). Local-implicit boards read
/// everything (house shortcut, mirror of routes_company_search).
async fn board_can_read_project(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    project_id: Uuid,
) -> Result<bool, ApiError> {
    let Actor::Board {
        user_id,
        source,
        instance_admin,
        ..
    } = actor
    else {
        return Ok(false);
    };
    if *source == BoardSource::LocalImplicit {
        return Ok(true);
    }
    let principal = user_id.to_string();
    let inputs = state
        .store
        .load_authorization_inputs(company_id, "user", &principal, None, Some(project_id))
        .await?;
    let decide_actor = DecideActor::Board {
        user_id: Some(principal),
        source: *source,
        is_instance_admin: *instance_admin,
        ignore_instance_admin: false,
    };
    let decision = decide(
        &decide_actor,
        DecideAction::ProjectRead,
        &DecideResource::Project {
            company_id,
            project_id: Some(project_id),
        },
        &inputs,
    );
    Ok(decision.allowed)
}

fn board_actor_user_id(actor: &Actor) -> String {
    match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => user_id.to_string(),
        _ => "local-board".to_owned(),
    }
}

async fn add_project_access(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    // Validate BEFORE any auth assert (TS parity pin).
    let requested = match validate_add_body(&body) {
        Ok(ids) => ids,
        Err(details) => return Ok(validation_response(details)),
    };
    actor.require_board()?;
    let loaded = load_state(&state, &raw_id).await?;
    let agent_id = Uuid::parse_str(&raw_id).expect("load_state parsed it");
    actor
        .require_company(loaded.company_id)
        .map_err(masked_company_error)?;
    assert_company_permission(&state, &actor, loaded.company_id, "agents:create").await?;

    // Dedupe (order-preserving), existence fence (masked 404), then
    // per-project readability (403). The store tx re-verifies
    // existence and applies pending/parse/mismatch fences in TS
    // order, so these pre-checks only compute the readable set.
    let mut deduped: Vec<String> = Vec::new();
    for id in &requested {
        if !deduped.contains(id) {
            deduped.push(id.clone());
        }
    }
    let existing = state
        .store
        .projects_existing_in_company(loaded.company_id, &deduped)
        .await?;
    if existing.len() != deduped.len() {
        return Err(ApiError::not_found(PROJECT_UNAVAILABLE));
    }
    let mut readable: HashSet<String> = HashSet::new();
    for id in &deduped {
        let project_id = Uuid::parse_str(id).expect("validated uuid");
        if board_can_read_project(&state, &actor, loaded.company_id, project_id).await? {
            readable.insert(id.clone());
        }
    }
    let actor_user_id = board_actor_user_id(&actor);
    match state
        .store
        .add_agent_project_access(
            loaded.company_id,
            agent_id,
            &deduped,
            &readable,
            &actor_user_id,
        )
        .await?
    {
        AddProjectAccessOutcome::Added { next, .. }
        | AddProjectAccessOutcome::NoChange { next } => {
            Ok(Json(json!({ "projectIds": next, "canManage": true })).into_response())
        }
        AddProjectAccessOutcome::PendingApproval => Err(ApiError::conflict(PENDING_MESSAGE)),
        AddProjectAccessOutcome::PolicyReview => Err(ApiError::conflict(REVIEW_MESSAGE)),
        AddProjectAccessOutcome::PolicyChanged => Err(ApiError::conflict(CHANGED_MESSAGE)),
        AddProjectAccessOutcome::ProjectUnavailable => {
            Err(ApiError::not_found(PROJECT_UNAVAILABLE))
        }
        AddProjectAccessOutcome::ProjectUnreadable => Err(ApiError::forbidden(PROJECT_UNAVAILABLE)),
        AddProjectAccessOutcome::NotFound => Err(ApiError::not_found(AGENT_NOT_FOUND)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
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
            "paperclip-agent-project-access-test-{}-{}",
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
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let state = AppState::new(store, local_config());
        let router = Router::new().merge(routes()).with_state(state.clone());
        (router, state)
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

    async fn seed_agent(state: &AppState, cid: Uuid, pending: bool) -> Uuid {
        state
            .store
            .create_agent(
                cid,
                "Agent A",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                None,
                pending,
            )
            .await
            .expect("agent")
            .id
    }

    async fn seed_project(state: &AppState, cid: Uuid, name: &str) -> Uuid {
        state
            .store
            .create_project(cid, None, name, None)
            .await
            .expect("project")
            .id
    }

    async fn set_permissions(state: &AppState, agent: Uuid, raw: &str) {
        sqlx::query("UPDATE agents SET permissions = ? WHERE id = ?")
            .bind(raw)
            .bind(agent.to_string())
            .execute(state.store.pool())
            .await
            .expect("seed permissions");
    }

    fn low_trust(cid: Uuid, previous: &[String]) -> String {
        json!({
            "trustPreset": "low_trust_review",
            "authorizationPolicy": { "trustBoundary": {
                "mode": "low_trust_review",
                "companyId": cid.to_string(),
                "projectIds": previous,
            }},
        })
        .to_string()
    }

    fn uri(agent: Uuid) -> String {
        format!("/api/agents/{agent}/project-access")
    }

    async fn audit_count(state: &AppState, agent: Uuid) -> i64 {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM activity_log \
             WHERE action = 'agent.project_access_added' AND entity_id = ?",
        )
        .bind(agent.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("count activity")
    }

    #[tokio::test]
    async fn get_defaults_and_can_manage_matrix() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "XA").await;
        let agent = seed_agent(&state, cid, false).await;
        // Standard agent: empty list, canManage false.
        let (status, body) = send(
            router.clone(),
            request(Method::GET, &uri(agent), None, true),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({ "projectIds": [], "canManage": false }));
        // Low-trust agent with a stored grant: list verbatim, canManage true
        // for the local board (agents:create held via admin bypass).
        let project = seed_project(&state, cid, "P1").await;
        set_permissions(&state, agent, &low_trust(cid, &[project.to_string()])).await;
        let (status, body) = send(router, request(Method::GET, &uri(agent), None, true)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["projectIds"], json!([project.to_string()]));
        assert_eq!(body["canManage"], json!(true));
    }

    #[tokio::test]
    async fn post_add_idempotent_and_audit() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "XB").await;
        let agent = seed_agent(&state, cid, false).await;
        let p1 = seed_project(&state, cid, "P1").await;
        set_permissions(&state, agent, &low_trust(cid, &[])).await;
        let add = json!({ "projectIds": [p1.to_string()] });
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &uri(agent), Some(add.clone()), true),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            json!({ "projectIds": [p1.to_string()], "canManage": true })
        );
        assert_eq!(audit_count(&state, agent).await, 1);
        // Idempotent re-add (with duplicate in request): 200, no new audit.
        let (status, body) = send(
            router,
            request(
                Method::POST,
                &uri(agent),
                Some(json!({ "projectIds": [p1.to_string(), p1.to_string()] })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["canManage"], json!(true));
        assert_eq!(audit_count(&state, agent).await, 1);
    }

    #[tokio::test]
    async fn post_validation_precedes_auth_and_strictness() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "XC").await;
        let agent = seed_agent(&state, cid, false).await;
        let project = seed_project(&state, cid, "P1").await;
        for bad in [
            json!({}),
            json!({ "projectIds": [] }),
            json!({ "projectIds": [project.to_string()], "trustPreset": "standard" }),
            json!({ "projectIds": ["not-a-uuid"] }),
            json!({ "projectIds": vec![project.to_string(); 101] }),
            json!({ "projectIds": project.to_string() }),
        ] {
            let (status, body) = send(
                router.clone(),
                request(Method::POST, &uri(agent), Some(bad.clone()), false),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad} -> {body}");
            assert_eq!(body["error"], json!("Validation error"));
        }
        // Valid body unauthenticated → 401 (house divergence, recorded).
        let (status, _) = send(
            router,
            request(
                Method::POST,
                &uri(agent),
                Some(json!({ "projectIds": [project.to_string()] })),
                false,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn post_foreign_project_404_and_stored_unchanged() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "XD").await;
        let other = seed_company(&state, "XD2").await;
        let agent = seed_agent(&state, cid, false).await;
        let foreign = seed_project(&state, other, "Foreign").await;
        let seed = low_trust(cid, &[]);
        set_permissions(&state, agent, &seed).await;
        let (status, body) = send(
            router,
            request(
                Method::POST,
                &uri(agent),
                Some(json!({ "projectIds": [foreign.to_string()] })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("A selected project is unavailable"));
        let stored = state
            .store
            .get_agent_permissions(agent)
            .await
            .expect("read back");
        assert_eq!(stored.to_string(), seed);
        assert_eq!(audit_count(&state, agent).await, 0);
    }

    #[tokio::test]
    async fn post_pending_standard_and_corrupt_409s_byte_exact() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "XE").await;
        let project = seed_project(&state, cid, "P1").await;
        let add = json!({ "projectIds": [project.to_string()] });

        let pending = seed_agent(&state, cid, true).await;
        set_permissions(&state, pending, &low_trust(cid, &[])).await;
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &uri(pending), Some(add.clone()), true),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            json!("Pending approval agent permissions cannot be changed before board approval")
        );

        let standard = seed_agent(&state, cid, false).await;
        set_permissions(&state, standard, r#"{"trustPreset":"standard"}"#).await;
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &uri(standard), Some(add.clone()), true),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            json!("The agent’s trust settings changed. Refresh before adding project access.")
        );

        let corrupt = seed_agent(&state, cid, false).await;
        set_permissions(&state, corrupt, "not json").await;
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &uri(corrupt), Some(add), true),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            json!("The agent’s trust settings need review before adding project access.")
        );
        // GET on corrupt stored: tolerated empty read.
        let (status, body) = send(router, request(Method::GET, &uri(corrupt), None, true)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({ "projectIds": [], "canManage": false }));
    }

    async fn finish(result: Result<Response, ApiError>) -> (StatusCode, Value) {
        let response = result.unwrap_or_else(ApiError::into_response);
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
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
    async fn viewer_reads_list_but_cannot_post() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "XF").await;
        let agent = seed_agent(&state, cid, false).await;
        let project = seed_project(&state, cid, "P1").await;
        set_permissions(&state, agent, &low_trust(cid, &[project.to_string()])).await;
        let viewer = member_with_role(&state, cid, "viewer", "Viewer").await;

        let result = get_project_access(
            State(state.clone()),
            session_board(viewer, vec![cid]),
            Path(agent.to_string()),
        )
        .await;
        let (status, body) = finish(result).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["projectIds"], json!([project.to_string()]));
        assert_eq!(body["canManage"], json!(false));

        let result = add_project_access(
            State(state),
            session_board(viewer, vec![cid]),
            Path(agent.to_string()),
            Json(json!({ "projectIds": [project.to_string()] })),
        )
        .await;
        let (status, _) = finish(result).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn agent_actor_and_cross_company_masked() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "XG").await;
        let other_cid = seed_company(&state, "XG2").await;
        let agent = seed_agent(&state, cid, false).await;
        let project = seed_project(&state, cid, "P1").await;
        set_permissions(&state, agent, &low_trust(cid, &[])).await;
        let agent_actor = Actor::Agent {
            agent_id: agent,
            company_id: cid,
            responsible_user_id: "local-board".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        };
        // Agent actor: GET and POST both board-refused.
        let result = get_project_access(
            State(state.clone()),
            agent_actor.clone(),
            Path(agent.to_string()),
        )
        .await;
        let (status, _) = finish(result).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let result = add_project_access(
            State(state.clone()),
            agent_actor,
            Path(agent.to_string()),
            Json(json!({ "projectIds": [project.to_string()] })),
        )
        .await;
        let (status, _) = finish(result).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Foreign-company board: masked 404 identical to unknown id,
        // and garbage ids mask the same way.
        let outsider = member_with_role(&state, other_cid, "owner", "Outsider").await;
        let foreign = get_project_access(
            State(state.clone()),
            session_board(outsider, vec![other_cid]),
            Path(agent.to_string()),
        )
        .await;
        let (status, foreign_body) = finish(foreign).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{foreign_body}");
        let unknown = get_project_access(
            State(state.clone()),
            session_board(outsider, vec![other_cid]),
            Path(Uuid::new_v4().to_string()),
        )
        .await;
        let (_, unknown_body) = finish(unknown).await;
        assert_eq!(foreign_body, unknown_body);
        let garbage = get_project_access(
            State(state),
            session_board(outsider, vec![other_cid]),
            Path("not-a-uuid".to_owned()),
        )
        .await;
        let (status, garbage_body) = finish(garbage).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{garbage_body}");
        assert_eq!(garbage_body, foreign_body);
    }

    #[tokio::test]
    async fn post_unreadable_private_project_403_unavailable() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "XH").await;
        let agent = seed_agent(&state, cid, false).await;
        let project = seed_project(&state, cid, "Private").await;
        sqlx::query("UPDATE projects SET visibility = 'private' WHERE id = ?")
            .bind(project.to_string())
            .execute(state.store.pool())
            .await
            .expect("make private");
        set_permissions(&state, agent, &low_trust(cid, &[])).await;
        let owner = member_with_role(&state, cid, "owner", "Owner").await;
        let result = add_project_access(
            State(state),
            session_board(owner, vec![cid]),
            Path(agent.to_string()),
            Json(json!({ "projectIds": [project.to_string()] })),
        )
        .await;
        let (status, body) = finish(result).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], json!("A selected project is unavailable"));
    }
}
