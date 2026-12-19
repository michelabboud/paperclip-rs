//! Agent interaction permissions (W3-04):\n//! `GET/PATCH /api/agents/{id}/interaction-permissions` over the\n//! parity-in-place `agents.permissions.interactions` store (no\n//! migration; TS stores sparse boolean overrides in the same\n//! JSONB slot).\n//!\n//! **INERTNESS NOTICE (loud, deliberate):** stored denials do NOT\n//! yet block anything. The veto evaluator (`agentInteractionDenial`\n//! in TS, ~70 assert sites + delivery recheck) is the named\n//! follow-up **W3-04b**. Until it lands, this module is an admin\n//! surface over inert storage: PATCH writes + audits succeed, but\n//! agents ignore the overrides. See\n//! `docs/plans/parity/w3-04-agent-interaction-permissions.md`.\n//!\n//! Frozen divergences (plan §"Frozen divergence decisions"):\n//! route-local GET gate (Rust `decide` has no `agent_config:read`),\n//! house `require_board` / `assert_company_permission` 403 bodies\n//! (TS-exact board/decision bodies not reproduced), corrupt-stored\n//! GET answers the same 409 as PATCH, and no smuggle guard is\n//! needed (Rust generic agent create/PATCH cannot write\n//! `permissions` at all — `AgentUpdate` has no such field).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::{ApplyInteractionsOutcome, parse_stored_interactions};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;

pub const INTERACTION_KEYS: [&str; 11] = [
    "canAssignTasksToAgents",
    "canReceiveAssignmentsFromAgents",
    "canAssignTasksToHumans",
    "canMentionAgents",
    "canReceiveMentionsFromAgents",
    "canCommentOnOtherTasks",
    "canReceiveCommentsFromAgents",
    "canEditOtherTasks",
    "canReceiveTaskEditsFromAgents",
    "canConfigureOtherAgents",
    "canReceiveConfigurationChangesFromAgents",
];

const AGENT_NOT_FOUND: &str = "Agent not found";
const CORRUPT_MESSAGE: &str = "Stored interaction permissions are invalid";
const PENDING_MESSAGE: &str =
    "Pending approval agent permissions cannot be changed before board approval";

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route(
        "/api/agents/{id}/interaction-permissions",
        get(get_interaction_permissions).patch(patch_interaction_permissions),
    )
}

/// Strict UUID shape (TS `isUuidLike` is v1–5 only): braced/urn/
/// v6/slug forms are rejected even though `Uuid::parse_str`
/// accepts some. **Documented divergence:** v7 is also accepted
/// because the Rust store generates v7 ids for every agent —
/// a v1–5-only gate would 400 every real agent.
fn is_uuid_like_v1_5(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(index, byte)| match index {
        8 | 13 | 18 | 23 => *byte == b'-',
        14 => (b'1'..=b'5').contains(byte) || *byte == b'7',
        _ => byte.is_ascii_hexdigit(),
    })
}

fn parse_path_id(raw: &str) -> Result<Uuid, ApiError> {
    if !is_uuid_like_v1_5(raw) {
        return Err(ApiError::bad_request("Agent ID must be a UUID"));
    }
    Uuid::parse_str(raw).map_err(|_| ApiError::bad_request("Agent ID must be a UUID"))
}

fn corrupt_response() -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "error": CORRUPT_MESSAGE,
            "details": { "code": "invalid_agent_interaction_permissions" },
        })),
    )
        .into_response()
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

/// Strict 11-key validator: each value `boolean|null`, non-empty.
/// Returns the merge patch in body order. TS validates before any
/// auth assert on PATCH (400 even unauthenticated) — preserved.
fn validate_patch(body: &Value) -> Result<Vec<(String, Option<bool>)>, Vec<String>> {
    let Some(object) = body.as_object() else {
        return Err(vec!["body must be an object".to_owned()]);
    };
    if object.is_empty() {
        return Err(vec![
            "Provide at least one interaction permission".to_owned(),
        ]);
    }
    let mut details = Vec::new();
    let mut patch = Vec::with_capacity(object.len());
    for (key, value) in object {
        if !INTERACTION_KEYS.contains(&key.as_str()) {
            details.push(format!("Unrecognized key: {key}"));
            continue;
        }
        match value {
            Value::Bool(flag) => patch.push((key.clone(), Some(*flag))),
            Value::Null => patch.push((key.clone(), None)),
            _ => details.push(format!("{key} must be a boolean or null")),
        }
    }
    if details.is_empty() {
        Ok(patch)
    } else {
        Err(details)
    }
}

fn state_body(agent_id: Uuid, company_id: Uuid, overrides: &Map<String, Value>) -> Value {
    let mut effective = Map::new();
    for key in INTERACTION_KEYS {
        let denied = matches!(overrides.get(key), Some(Value::Bool(false)));
        effective.insert(key.to_owned(), Value::Bool(!denied));
    }
    json!({
        "agentId": agent_id,
        "companyId": company_id,
        "overrides": Value::Object(overrides.clone()),
        "effective": Value::Object(effective),
    })
}

/// Parse the raw stored `permissions` text under the one shared
/// corruption rule (db `parse_stored_interactions`).
fn stored_overrides(raw: &str) -> Result<Map<String, Value>, ApiError> {
    let parsed: Value =
        serde_json::from_str(raw).map_err(|_| ApiError::conflict(CORRUPT_MESSAGE))?;
    parse_stored_interactions(&parsed).ok_or_else(|| ApiError::conflict(CORRUPT_MESSAGE))
}

async fn load_state(
    state: &AppState,
    agent_id: Uuid,
) -> Result<paperclip_db::AgentInteractionState, ApiError> {
    state
        .store
        .get_agent_interaction_state(agent_id)
        .await?
        .ok_or_else(|| ApiError::not_found(AGENT_NOT_FOUND))
}

async fn get_interaction_permissions(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
) -> Result<Response, ApiError> {
    let agent_id = parse_path_id(&raw_id)?;
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let loaded = load_state(&state, agent_id).await?;
    match &actor {
        Actor::Agent {
            agent_id: own_id,
            company_id,
            ..
        } => {
            if *company_id != loaded.company_id {
                return Err(ApiError::not_found(AGENT_NOT_FOUND));
            }
            if *own_id != agent_id {
                return Err(ApiError::forbidden("agent config read access required"));
            }
        }
        Actor::Board { .. } => {
            actor
                .require_company(loaded.company_id)
                .map_err(masked_company_error)?;
        }
        Actor::None => unreachable!("rejected above"),
    }
    let overrides = match stored_overrides(&loaded.permissions) {
        Ok(map) => map,
        Err(_) => return Ok(corrupt_response()),
    };
    Ok(Json(state_body(agent_id, loaded.company_id, &overrides)).into_response())
}

async fn patch_interaction_permissions(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    // Validate BEFORE any auth assert (TS parity pin).
    let patch = match validate_patch(&body) {
        Ok(patch) => patch,
        Err(details) => return Ok(validation_response(details)),
    };
    actor.require_board()?;
    let agent_id = parse_path_id(&raw_id)?;
    let loaded = load_state(&state, agent_id).await?;
    actor
        .require_company(loaded.company_id)
        .map_err(masked_company_error)?;
    assert_company_permission(
        &state,
        &actor,
        loaded.company_id,
        "users:manage_permissions",
    )
    .await?;
    // No plugin-origin actor exists in Rust (Actor is Board/Agent/
    // None), so TS's plugin-origin refusal branch is vacuous here.
    let actor_user_id = match &actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => user_id.to_string(),
        _ => "local-board".to_owned(),
    };
    match state
        .store
        .apply_agent_interaction_patch(loaded.company_id, agent_id, &patch, &actor_user_id)
        .await?
    {
        ApplyInteractionsOutcome::Updated { after, .. } => {
            let overrides = after.as_object().cloned().unwrap_or_default();
            Ok(Json(state_body(agent_id, loaded.company_id, &overrides)).into_response())
        }
        ApplyInteractionsOutcome::PendingApproval => Err(ApiError::conflict(PENDING_MESSAGE)),
        ApplyInteractionsOutcome::CorruptStored => Ok(corrupt_response()),
        ApplyInteractionsOutcome::NotFound => Err(ApiError::not_found(AGENT_NOT_FOUND)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_core;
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
            "paperclip-agent-interactions-route-test-{}-{}",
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
        let router = Router::new()
            .merge(routes_core::routes())
            .merge(routes())
            .with_state(state.clone());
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

    async fn seed_company(state: &AppState, prefix: &str) -> Uuid {
        state
            .store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .expect("company")
            .id
    }

    fn uri(agent_id: Uuid) -> String {
        format!("/api/agents/{agent_id}/interaction-permissions")
    }

    async fn activity_count(state: &AppState, agent_id: Uuid) -> i64 {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM activity_log \
             WHERE action = 'agent.interaction_permissions_updated' AND entity_id = ?",
        )
        .bind(agent_id.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("count activity")
    }

    #[tokio::test]
    async fn get_defaults_all_effective_true_and_sparse_overrides() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GA").await;
        let agent = seed_agent(&state, cid, false).await;
        let (status, body) = send(router, request(Method::GET, &uri(agent), None, true)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["agentId"], json!(agent.to_string()));
        assert_eq!(body["companyId"], json!(cid.to_string()));
        assert_eq!(body["overrides"], json!({}));
        let effective = body["effective"].as_object().expect("effective object");
        assert_eq!(effective.len(), INTERACTION_KEYS.len());
        for key in INTERACTION_KEYS {
            assert_eq!(effective[key], json!(true), "{key}");
        }
    }

    #[tokio::test]
    async fn patch_set_then_null_round_trip_and_audit() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GB").await;
        let agent = seed_agent(&state, cid, false).await;
        let (status, body) = send(
            router.clone(),
            request(
                Method::PATCH,
                &uri(agent),
                Some(json!({ "canMentionAgents": false })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["overrides"], json!({ "canMentionAgents": false }));
        assert_eq!(body["effective"]["canMentionAgents"], json!(false));
        assert_eq!(body["effective"]["canEditOtherTasks"], json!(true));

        let (status, body) = send(
            router.clone(),
            request(
                Method::PATCH,
                &uri(agent),
                Some(json!({ "canMentionAgents": null })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["overrides"], json!({}));
        assert_eq!(body["effective"]["canMentionAgents"], json!(true));
        assert_eq!(activity_count(&state, agent).await, 2);
    }

    #[tokio::test]
    async fn patch_validation_precedes_auth() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GC").await;
        let agent = seed_agent(&state, cid, false).await;
        // Unauthenticated (no board extension) + malformed bodies → 400 envelope.
        for bad in [
            json!({}),
            json!({ "unknownKey": true }),
            json!({ "canMentionAgents": "false" }),
        ] {
            let (status, body) = send(
                router.clone(),
                request(Method::PATCH, &uri(agent), Some(bad.clone()), false),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad} -> {body}");
            assert_eq!(body["error"], json!("Validation error"));
            assert!(body["details"].is_array(), "{body}");
        }
        let (_, body) = send(
            router.clone(),
            request(Method::PATCH, &uri(agent), Some(json!({})), false),
        )
        .await;
        assert_eq!(
            body["details"][0],
            json!("Provide at least one interaction permission")
        );
        // Valid body unauthenticated → 401 (validation passed, auth next).
        let (status, _) = send(
            router,
            request(
                Method::PATCH,
                &uri(agent),
                Some(json!({ "canMentionAgents": false })),
                false,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn uuid_gate_and_masked_404() {
        let (router, state) = local_router().await;
        let _cid = seed_company(&state, "GD").await;
        for bad_id in ["not-a-uuid", Uuid::nil().to_string().as_str()] {
            let (status, body) = send(
                router.clone(),
                request(
                    Method::GET,
                    &format!("/api/agents/{bad_id}/interaction-permissions"),
                    None,
                    true,
                ),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_id} -> {body}");
            assert_eq!(body["error"], json!("Agent ID must be a UUID"));
        }
        // v6 shape is rejected (v7 is accepted: documented divergence,
        // the Rust store mints v7 agent ids).
        let mut v6_shape = Uuid::new_v4().to_string();
        v6_shape.replace_range(14..15, "6");
        let (status, body) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/agents/{v6_shape}/interaction-permissions"),
                None,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], json!("Agent ID must be a UUID"));
        // Unknown v4 → masked 404.
        let (status, body) = send(
            router,
            request(Method::GET, &uri(Uuid::new_v4()), None, true),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body, json!({ "error": "Agent not found" }));
    }

    #[tokio::test]
    async fn patch_pending_and_corrupt_409s() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GE").await;
        let pending = seed_agent(&state, cid, true).await;
        let (status, body) = send(
            router.clone(),
            request(
                Method::PATCH,
                &uri(pending),
                Some(json!({ "canMentionAgents": false })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            json!("Pending approval agent permissions cannot be changed before board approval")
        );

        let agent = seed_agent(&state, cid, false).await;
        sqlx::query("UPDATE agents SET permissions = 'not json' WHERE id = ?")
            .bind(agent.to_string())
            .execute(state.store.pool())
            .await
            .expect("corrupt seed");
        let (status, body) = send(
            router.clone(),
            request(
                Method::PATCH,
                &uri(agent),
                Some(json!({ "canMentionAgents": false })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            json!("Stored interaction permissions are invalid")
        );
        assert_eq!(
            body["details"]["code"],
            json!("invalid_agent_interaction_permissions")
        );
        // GET on corrupt stored answers the same 409 (frozen decision 5).
        let (status, body) = send(router, request(Method::GET, &uri(agent), None, true)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["details"]["code"],
            json!("invalid_agent_interaction_permissions")
        );
        assert_eq!(activity_count(&state, agent).await, 0);
    }

    #[tokio::test]
    async fn generic_agent_routes_cannot_smuggle_interactions() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GF").await;
        let agent = seed_agent(&state, cid, false).await;
        // Generic PATCH /api/agents/{id} with a permissions body: the
        // `permissions` key is ignored (AgentUpdate has no such field).
        let (status, _) = send(
            router.clone(),
            request(
                Method::PATCH,
                &format!("/api/agents/{agent}"),
                Some(json!({
                    "permissions": { "interactions": { "canMentionAgents": false } }
                })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let stored = state
            .store
            .get_agent_permissions(agent)
            .await
            .expect("permissions after generic patch");
        assert_eq!(stored, json!({}), "stored permissions untouched: {stored}");
        // Generic create with an interactions body persists nothing.
        let (status, created) = send(
            router,
            request(
                Method::POST,
                &format!("/api/companies/{cid}/agents"),
                Some(json!({
                    "name": "Smuggler",
                    "permissions": { "interactions": { "canMentionAgents": false } }
                })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let new_id = Uuid::parse_str(created["id"].as_str().expect("agent id")).expect("uuid");
        let stored = state
            .store
            .get_agent_permissions(new_id)
            .await
            .expect("permissions after create");
        assert_eq!(stored, json!({}), "no smuggled interactions: {stored}");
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

    fn agent_actor(agent_id: Uuid, cid: Uuid) -> Actor {
        Actor::Agent {
            agent_id,
            company_id: cid,
            responsible_user_id: "local-board".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        }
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

    #[tokio::test]
    async fn get_agent_actor_matrix_and_masked_foreign_board() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "GG").await;
        let other_cid = seed_company(&state, "GG2").await;
        let agent = seed_agent(&state, cid, false).await;
        let peer_agent = seed_agent(&state, cid, false).await;

        // Self-read allowed.
        let result = get_interaction_permissions(
            State(state.clone()),
            agent_actor(agent, cid),
            Path(agent.to_string()),
        )
        .await;
        let (status, body) = finish(result).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Other agent, same company → 403.
        let result = get_interaction_permissions(
            State(state.clone()),
            agent_actor(peer_agent, cid),
            Path(agent.to_string()),
        )
        .await;
        let (status, body) = finish(result).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], json!("agent config read access required"));

        // Agent of a foreign company → masked 404, identical to unknown.
        let result = get_interaction_permissions(
            State(state.clone()),
            agent_actor(agent, other_cid),
            Path(agent.to_string()),
        )
        .await;
        let (status, foreign_body) = finish(result).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{foreign_body}");
        let result = get_interaction_permissions(
            State(state.clone()),
            agent_actor(agent, cid),
            Path(Uuid::new_v4().to_string()),
        )
        .await;
        let (status, unknown_body) = finish(result).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(foreign_body, unknown_body);
        assert_eq!(foreign_body, json!({ "error": "Agent not found" }));

        // Session board with no membership in the agent's company → masked 404.
        let outsider = session_board(Uuid::new_v4(), vec![other_cid]);
        let result =
            get_interaction_permissions(State(state), outsider, Path(agent.to_string())).await;
        let (status, body) = finish(result).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body, json!({ "error": "Agent not found" }));
    }

    #[tokio::test]
    async fn patch_requires_manage_permissions() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "GH").await;
        let agent = seed_agent(&state, cid, false).await;
        let patch_body = json!({ "canMentionAgents": false });

        // Agent actor → board-only refusal.
        let result = patch_interaction_permissions(
            State(state.clone()),
            agent_actor(agent, cid),
            Path(agent.to_string()),
            Json(patch_body.clone()),
        )
        .await;
        let (status, body) = finish(result).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        // Board member with admin role (no users:manage_permissions) → 403.
        let admin_user = state
            .store
            .create_user(
                "Admin Member",
                &format!("admin-{}@x.io", Uuid::new_v4()),
                None,
            )
            .await
            .expect("admin user");
        state
            .store
            .ensure_membership(cid, "user", &admin_user.id.to_string(), Some("admin"))
            .await
            .expect("admin membership");
        let result = patch_interaction_permissions(
            State(state.clone()),
            session_board(admin_user.id, vec![cid]),
            Path(agent.to_string()),
            Json(patch_body.clone()),
        )
        .await;
        let (status, body) = finish(result).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        // Board member with owner role (holds users:manage_permissions) → 200.
        let owner_user = state
            .store
            .create_user(
                "Owner Member",
                &format!("owner-{}@x.io", Uuid::new_v4()),
                None,
            )
            .await
            .expect("owner user");
        state
            .store
            .ensure_membership(cid, "user", &owner_user.id.to_string(), Some("owner"))
            .await
            .expect("owner membership");
        let result = patch_interaction_permissions(
            State(state),
            session_board(owner_user.id, vec![cid]),
            Path(agent.to_string()),
            Json(patch_body),
        )
        .await;
        let (status, body) = finish(result).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["overrides"], json!({ "canMentionAgents": false }));
    }
}
