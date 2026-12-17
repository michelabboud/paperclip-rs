//! Project side panels (P14): compatible project environments
//! for a company (with the caller's default) and the
//! external-object summary for a project. Outside objects are
//! wave 3, so the summary route checks project read access
//! and returns the empty summary shape. No migration and no
//! store change: environments and instance settings come from
//! the existing store ops.
//!
//! Gate pin (both routes): signed-in (401) -> path id parse
//! (404) -> company visibility (404) -> store reads. GETs use
//! the visibility gate (`can_access_company`) rather than
//! `require_company`, because the rights table gives viewers
//! 200 and `require_company` would 403 them (P07a/P08/P09
//! resolution); inaccessible companies still answer the
//! uniform 404.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::{EnvironmentRow, StoreError};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::services::skill_access::readable_project_ids;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/project-environments",
            get(list_project_environments),
        )
        .route(
            "/api/projects/{id}/external-object-summary",
            get(get_external_object_summary),
        )
}

type HandlerResult = Result<Response, ApiError>;

fn json_response(status: StatusCode, value: Value) -> HandlerResult {
    Ok((status, Json(value)).into_response())
}

/// Workspace-storage provider for one environment row (the
/// `projectStorageForEnvironment` slice this port supports):
/// `Some(None)` = kept with a null `storageProviderPluginId`;
/// `None` = the environment cannot host project workspaces.
fn storage_provider(env: &EnvironmentRow) -> Option<Option<Uuid>> {
    match env.driver.as_str() {
        "local" | "ssh" => Some(None),
        "sandbox" => {
            if env.config.get("provider").and_then(Value::as_str) == Some("fake") {
                None
            } else {
                Some(None)
            }
        }
        _ => None,
    }
}

/// Selection rules for the project-environment options object
/// (plan P14 Step 1, in order): preferred default resolution,
/// kubernetes/managed-sandbox overrides, storage-compatible
/// filtering, grouping, and the unavailable-default error.
pub(crate) fn project_environment_options(
    environments: &[EnvironmentRow],
    settings: &Value,
    agent_default_environment_id: Option<Uuid>,
) -> Value {
    let settings_default = settings
        .get("defaultEnvironmentId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text.trim()).ok());
    let forced_kubernetes = settings
        .get("general")
        .and_then(|general| general.get("executionMode"))
        .and_then(Value::as_str)
        == Some("kubernetes");
    let managed_only = settings
        .get("experimental")
        .and_then(|experimental| experimental.get("enableManagedSandboxOnly"))
        .and_then(Value::as_bool)
        == Some(true);
    let preferred_id = agent_default_environment_id.or(settings_default);

    let active = |env: &&EnvironmentRow| env.status == "active";
    let mut preferred = match preferred_id {
        Some(id) => environments.iter().filter(active).find(|env| env.id == id),
        None => environments
            .iter()
            .filter(active)
            .find(|env| env.driver == "local"),
    };
    if forced_kubernetes {
        preferred = environments.iter().filter(active).find(|env| {
            env.driver == "sandbox"
                && env.metadata.get("managedKubernetesSandbox") == Some(&Value::Bool(true))
        });
    } else if managed_only && preferred.is_none_or(|env| env.driver == "local") {
        preferred = environments.iter().filter(active).find(|env| {
            env.driver == "sandbox"
                && env.metadata.get("managedByPaperclip") == Some(&Value::Bool(true))
        });
    }

    let mut kept: Vec<&EnvironmentRow> = environments
        .iter()
        .filter(active)
        .filter(|env| {
            !(forced_kubernetes && Some(env.id) != preferred.map(|preferred| preferred.id))
        })
        .filter(|env| !(managed_only && env.driver == "local"))
        .filter(|env| storage_provider(env).is_some())
        .collect();
    kept.sort_by(|left, right| {
        (left.name.to_lowercase(), left.name.clone(), left.id).cmp(&(
            right.name.to_lowercase(),
            right.name.clone(),
            right.id,
        ))
    });

    let groups = if kept.is_empty() {
        Vec::new()
    } else {
        vec![json!({
            "storageProviderPluginId": Value::Null,
            "environments": kept
                .iter()
                .map(|env| json!({ "id": env.id.to_string(), "name": env.name }))
                .collect::<Vec<_>>(),
        })]
    };

    let default_available =
        preferred.is_some_and(|preferred| kept.iter().any(|env| env.id == preferred.id));
    let default_environment_id = if default_available {
        preferred.map(|preferred| preferred.id)
    } else if groups.len() == 1 {
        kept.first().map(|env| env.id)
    } else {
        None
    };

    let error = if default_environment_id.is_none()
        && (preferred_id.is_some() || forced_kubernetes || managed_only || !environments.is_empty())
    {
        Some(
            "The default environment cannot use project workspace storage. \
             Select an available environment or repair the default environment configuration.",
        )
    } else {
        None
    };

    json!({
        "groups": groups,
        "defaultEnvironmentId": default_environment_id.map(|id| id.to_string()),
        "error": error,
    })
}

async fn list_project_environments(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid_raw): Path<String>,
) -> HandlerResult {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let company_id =
        Uuid::parse_str(&cid_raw).map_err(|_| ApiError::not_found("company not found"))?;
    if !actor.can_access_company(company_id) {
        return Err(ApiError::not_found("company not found"));
    }
    state
        .store
        .get_company(company_id)
        .await
        .map_err(ApiError::from)?;
    let agent_default_environment_id = match &actor {
        Actor::Agent { agent_id, .. } => match state.store.get_agent(*agent_id).await {
            Ok(agent) if agent.company_id == company_id => agent.default_environment_id,
            Ok(_) => None,
            Err(StoreError::NotFound(_)) => None,
            Err(error) => return Err(ApiError::from(error)),
        },
        Actor::Board { .. } | Actor::None => None,
    };
    let settings = state
        .store
        .get_instance_settings()
        .await
        .map_err(ApiError::from)?;
    let environments = state
        .store
        .list_environments(Some("active"), None)
        .await
        .map_err(ApiError::from)?;
    json_response(
        StatusCode::OK,
        project_environment_options(&environments, &settings, agent_default_environment_id),
    )
}

async fn get_external_object_summary(
    State(state): State<AppState>,
    actor: Actor,
    Path(id_raw): Path<String>,
) -> HandlerResult {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let project_id =
        Uuid::parse_str(&id_raw).map_err(|_| ApiError::not_found("Project not found"))?;
    let project = state
        .store
        .get_project(project_id)
        .await
        .map_err(|error| match error {
            StoreError::NotFound(_) => ApiError::not_found("Project not found"),
            other => ApiError::from(other),
        })?;
    if !actor.can_access_company(project.company_id) {
        return Err(ApiError::not_found("Project not found"));
    }
    let readable = readable_project_ids(&state.store, &actor, project.company_id, &[project.id])
        .await
        .map_err(ApiError::from)?;
    if !readable.contains(&project.id) {
        return Err(ApiError::not_found("Project not found"));
    }
    json_response(
        StatusCode::OK,
        json!({
            "total": 0,
            "byStatusCategory": {},
            "byLiveness": {},
            "highestSeverity": "neutral",
            "staleCount": 0,
            "authRequiredCount": 0,
            "unreachableCount": 0,
            "objects": [],
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_core;
    use paperclip_db::Store;
    use paperclip_domain::{AdapterType, AgentRole, new_id};
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-project-side-panels-test-{}-{}",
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

    fn session_user(user_id: Uuid, company_id: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![company_id],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn agent_actor(agent_id: Uuid, company_id: Uuid, responsible: &str) -> Actor {
        Actor::Agent {
            agent_id,
            company_id,
            responsible_user_id: responsible.to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        }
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

    async fn envs_call(state: &AppState, actor: Actor, cid: &str) -> (StatusCode, Value) {
        finish(list_project_environments(State(state.clone()), actor, Path(cid.to_owned())).await)
            .await
    }

    async fn summary_call(state: &AppState, actor: Actor, id: &str) -> (StatusCode, Value) {
        finish(get_external_object_summary(State(state.clone()), actor, Path(id.to_owned())).await)
            .await
    }

    async fn seed_env(
        state: &AppState,
        name: &str,
        driver: &str,
        status: Option<&str>,
        config: &Value,
        env_vars: &Value,
        metadata: &Value,
    ) -> Uuid {
        state
            .store
            .create_environment(name, None, driver, status, config, env_vars, metadata)
            .await
            .expect("seed environment")
            .id
    }

    async fn set_general(state: &AppState, general: &Value) {
        state
            .store
            .get_instance_settings()
            .await
            .expect("settings row");
        sqlx::query(
            "UPDATE instance_settings SET general_json = ? WHERE singleton_key = 'default'",
        )
        .bind(general.to_string())
        .execute(state.store.pool())
        .await
        .expect("set general");
    }

    async fn seed_project(state: &AppState, company_id: Uuid, name: &str) -> Uuid {
        state
            .store
            .create_project(company_id, None, name, None)
            .await
            .expect("seed project")
            .id
    }

    async fn seed_member(state: &AppState, company_id: Uuid, email: &str, role: &str) -> Uuid {
        let user = state
            .store
            .create_user("Seed Person", email, None)
            .await
            .expect("seed user");
        state
            .store
            .ensure_membership(company_id, "user", &user.id.to_string(), Some(role))
            .await
            .expect("seed membership");
        user.id
    }

    #[tokio::test]
    async fn project_environments_empty_company_returns_empty_and_null_error() {
        let (router, state) = setup().await;
        let company_id = create_company(&router, "EA").await;
        for _ in 0..2 {
            let (status, body) = envs_call(&state, local_board(), &company_id.to_string()).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(
                body,
                json!({ "groups": [], "defaultEnvironmentId": null, "error": null })
            );
        }
    }

    #[tokio::test]
    async fn project_environments_groups_active_envs_sorts_and_omits_secrets() {
        let (router, state) = setup().await;
        let company_id = create_company(&router, "EB").await;
        let local_id = seed_env(
            &state,
            "Local Main",
            "local",
            None,
            &json!({}),
            &json!({}),
            &json!({}),
        )
        .await;
        seed_env(
            &state,
            "ssh-box",
            "ssh",
            None,
            &json!({ "endpoint": "secret-token" }),
            &json!({ "API_KEY": "hunter2" }),
            &json!({ "note": "hidden" }),
        )
        .await;
        seed_env(
            &state,
            "Sandbox One",
            "sandbox",
            None,
            &json!({ "provider": "docker" }),
            &json!({}),
            &json!({}),
        )
        .await;
        seed_env(
            &state,
            "Fake Sandbox",
            "sandbox",
            None,
            &json!({ "provider": "fake" }),
            &json!({}),
            &json!({}),
        )
        .await;
        seed_env(
            &state,
            "Old Ssh",
            "ssh",
            Some("archived"),
            &json!({}),
            &json!({}),
            &json!({}),
        )
        .await;
        seed_env(
            &state,
            "Plugin Env",
            "plugin",
            None,
            &json!({}),
            &json!({}),
            &json!({}),
        )
        .await;

        let (status, body) = envs_call(&state, local_board(), &company_id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["error"], Value::Null);
        assert_eq!(body["defaultEnvironmentId"], local_id.to_string());
        assert_eq!(body["groups"].as_array().map(Vec::len), Some(1));
        assert_eq!(body["groups"][0]["storageProviderPluginId"], Value::Null);
        let names: Vec<&str> = body["groups"][0]["environments"]
            .as_array()
            .expect("environments array")
            .iter()
            .map(|env| env["name"].as_str().expect("name"))
            .collect();
        assert_eq!(names, ["Local Main", "Sandbox One", "ssh-box"]);
        for env in body["groups"][0]["environments"].as_array().expect("array") {
            assert_eq!(env.as_object().expect("object").len(), 2, "{env}");
        }
        let serialized = body.to_string();
        assert!(!serialized.contains("secret-token"), "{body}");
        assert!(!serialized.contains("hunter2"), "{body}");
        assert!(!serialized.contains("\"config\""), "{body}");
        assert!(!serialized.contains("\"envVars\""), "{body}");
        assert!(!serialized.contains("\"metadata\""), "{body}");
    }

    #[tokio::test]
    async fn project_environments_prefers_agent_then_instance_default_then_local() {
        let (router, state) = setup().await;
        let company_id = create_company(&router, "EC").await;
        let local_id = seed_env(
            &state,
            "Local Main",
            "local",
            None,
            &json!({}),
            &json!({}),
            &json!({}),
        )
        .await;
        let ssh_id = seed_env(
            &state,
            "standby-ssh",
            "ssh",
            None,
            &json!({}),
            &json!({}),
            &json!({}),
        )
        .await;
        let agent = state
            .store
            .create_agent(
                company_id,
                "Pref Agent",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("seed agent");
        let agent_actor = agent_actor(agent.id, company_id, "local-board");

        // No defaults anywhere: local wins for board and agent.
        let (status, body) = envs_call(&state, local_board(), &company_id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["defaultEnvironmentId"], local_id.to_string());

        // Instance default beats local for the board.
        state
            .store
            .set_instance_default_environment(Some(ssh_id))
            .await
            .expect("set default");
        let (_, body) = envs_call(&state, local_board(), &company_id.to_string()).await;
        assert_eq!(body["defaultEnvironmentId"], ssh_id.to_string(), "{body}");

        // Agent default beats instance default.
        sqlx::query("UPDATE agents SET default_environment_id = ? WHERE id = ?")
            .bind(local_id.to_string())
            .bind(agent.id.to_string())
            .execute(state.store.pool())
            .await
            .expect("set agent default");
        let (_, body) = envs_call(&state, agent_actor.clone(), &company_id.to_string()).await;
        assert_eq!(body["defaultEnvironmentId"], local_id.to_string(), "{body}");

        // Clearing the agent default falls back to the instance default.
        sqlx::query("UPDATE agents SET default_environment_id = NULL WHERE id = ?")
            .bind(agent.id.to_string())
            .execute(state.store.pool())
            .await
            .expect("clear agent default");
        let (_, body) = envs_call(&state, agent_actor, &company_id.to_string()).await;
        assert_eq!(body["defaultEnvironmentId"], ssh_id.to_string(), "{body}");
    }

    #[tokio::test]
    async fn project_environments_honors_managed_only_and_forced_kubernetes() {
        let (router, state) = setup().await;
        let company_id = create_company(&router, "ED").await;
        seed_env(
            &state,
            "Local Main",
            "local",
            None,
            &json!({}),
            &json!({}),
            &json!({}),
        )
        .await;
        let managed_id = seed_env(
            &state,
            "managed-sandbox",
            "sandbox",
            None,
            &json!({}),
            &json!({}),
            &json!({ "managedByPaperclip": true }),
        )
        .await;
        let k8s_id = seed_env(
            &state,
            "k8s-sandbox",
            "sandbox",
            None,
            &json!({}),
            &json!({}),
            &json!({ "managedKubernetesSandbox": true }),
        )
        .await;
        seed_env(
            &state,
            "plain-sandbox",
            "sandbox",
            None,
            &json!({}),
            &json!({}),
            &json!({}),
        )
        .await;

        // Managed-only hides local and defaults to the managed sandbox.
        state
            .store
            .set_instance_experimental(&json!({ "enableManagedSandboxOnly": true }))
            .await
            .expect("managed only");
        let (status, body) = envs_call(&state, local_board(), &company_id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["defaultEnvironmentId"],
            managed_id.to_string(),
            "{body}"
        );
        assert_eq!(body["error"], Value::Null);
        let names: Vec<&str> = body["groups"][0]["environments"]
            .as_array()
            .expect("array")
            .iter()
            .map(|env| env["name"].as_str().expect("name"))
            .collect();
        assert!(!names.contains(&"Local Main"), "{body}");

        // Clearing managed-only restores the local default.
        state
            .store
            .set_instance_experimental(&json!({ "enableManagedSandboxOnly": null }))
            .await
            .expect("clear managed only");
        let (_, body) = envs_call(&state, local_board(), &company_id.to_string()).await;
        let names: Vec<&str> = body["groups"][0]["environments"]
            .as_array()
            .expect("array")
            .iter()
            .map(|env| env["name"].as_str().expect("name"))
            .collect();
        assert!(names.contains(&"Local Main"), "{body}");

        // Forced kubernetes exposes only the managed-kubernetes sandbox.
        set_general(&state, &json!({ "executionMode": "kubernetes" })).await;
        let (_, body) = envs_call(&state, local_board(), &company_id.to_string()).await;
        assert_eq!(body["defaultEnvironmentId"], k8s_id.to_string(), "{body}");
        assert_eq!(body["error"], Value::Null);
        let names: Vec<&str> = body["groups"][0]["environments"]
            .as_array()
            .expect("array")
            .iter()
            .map(|env| env["name"].as_str().expect("name"))
            .collect();
        assert_eq!(names, ["k8s-sandbox"], "{body}");
    }

    #[tokio::test]
    async fn project_environments_reports_error_when_default_unavailable_and_only_incompatible_exist()
     {
        // Fake-only sandbox: environments exist but none is kept.
        let (router, state) = setup().await;
        let company_id = create_company(&router, "EE").await;
        seed_env(
            &state,
            "Fake Sandbox",
            "sandbox",
            None,
            &json!({ "provider": "fake" }),
            &json!({}),
            &json!({}),
        )
        .await;
        let (status, body) = envs_call(&state, local_board(), &company_id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["groups"], json!([]));
        assert_eq!(body["defaultEnvironmentId"], Value::Null);
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|e| e.contains("cannot use project workspace storage")),
            "{body}"
        );

        // Archived default: preferred id set but the row is archived.
        let (router, state) = setup().await;
        let company_id = create_company(&router, "EF").await;
        let local_id = seed_env(
            &state,
            "Local Main",
            "local",
            None,
            &json!({}),
            &json!({}),
            &json!({}),
        )
        .await;
        state
            .store
            .set_instance_default_environment(Some(local_id))
            .await
            .expect("set default");
        sqlx::query("UPDATE environments SET status = 'archived' WHERE id = ?")
            .bind(local_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("archive default");
        let (status, body) = envs_call(&state, local_board(), &company_id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["defaultEnvironmentId"], Value::Null);
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|e| e.contains("cannot use project workspace storage")),
            "{body}"
        );
    }

    #[tokio::test]
    async fn external_object_summary_returns_empty_shape_for_open_project_repeatedly() {
        let (router, state) = setup().await;
        let company_id = create_company(&router, "EG").await;
        let project_id = seed_project(&state, company_id, "Open Project").await;
        let expected = json!({
            "total": 0,
            "byStatusCategory": {},
            "byLiveness": {},
            "highestSeverity": "neutral",
            "staleCount": 0,
            "authRequiredCount": 0,
            "unreachableCount": 0,
            "objects": [],
        });
        for _ in 0..2 {
            let (status, body) = summary_call(&state, local_board(), &project_id.to_string()).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body, expected);
        }
    }

    #[tokio::test]
    async fn external_object_summary_enforces_private_project_access_for_other_person_and_agent() {
        let (router, state) = setup().await;
        let company_id = create_company(&router, "EH").await;
        let project_id = seed_project(&state, company_id, "Secret Project").await;
        sqlx::query("UPDATE projects SET visibility = 'private' WHERE id = ?")
            .bind(project_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("mark private");

        // Local board reads private projects.
        let (status, _) = summary_call(&state, local_board(), &project_id.to_string()).await;
        assert_eq!(status, StatusCode::OK);

        // Instance admin reads private projects.
        let admin_id = seed_member(&state, company_id, "admin@example.com", "operator").await;
        let admin = Actor::Board {
            user_id: admin_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: true,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        };
        let (status, body) = summary_call(&state, admin, &project_id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Member and viewer without a grant get the uniform 404.
        let member_id = seed_member(&state, company_id, "member@example.com", "operator").await;
        let viewer_id = seed_member(&state, company_id, "viewer@example.com", "viewer").await;
        let granted_id = seed_member(&state, company_id, "granted@example.com", "operator").await;
        for actor in [
            session_user(member_id, company_id),
            session_user(viewer_id, company_id),
        ] {
            let (status, body) = summary_call(&state, actor, &project_id.to_string()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
            assert!(body.to_string().contains("Project not found"), "{body}");
        }

        // Granting the second person opens it for them only.
        state
            .store
            .insert_project_access_member(company_id, project_id, "user", &granted_id.to_string())
            .await
            .expect("grant person");
        let (status, _) = summary_call(
            &state,
            session_user(granted_id, company_id),
            &project_id.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = summary_call(
            &state,
            session_user(member_id, company_id),
            &project_id.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Same-company agent: 404 before the agent grant, 200 after.
        let agent = state
            .store
            .create_agent(
                company_id,
                "Watcher",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("local-board"),
                false,
            )
            .await
            .expect("seed agent");
        let agent_actor = agent_actor(agent.id, company_id, "local-board");
        let (status, _) = summary_call(&state, agent_actor.clone(), &project_id.to_string()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        state
            .store
            .insert_project_access_member(company_id, project_id, "agent", &agent.id.to_string())
            .await
            .expect("grant agent");
        let (status, body) = summary_call(&state, agent_actor, &project_id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn bad_inputs_and_other_companies_are_not_found() {
        let (router, state) = setup().await;
        let company_id = create_company(&router, "EI").await;
        let other_company = create_company(&router, "EJ").await;
        let project_id = seed_project(&state, company_id, "Mine").await;
        let member = session_user(new_id(), company_id);

        // Environments route: malformed, unknown, and foreign ids.
        for (actor, cid) in [
            (local_board(), "not-a-uuid".to_owned()),
            (local_board(), new_id().to_string()),
            (member.clone(), other_company.to_string()),
        ] {
            let (status, _) = envs_call(&state, actor, &cid).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{cid}");
        }

        // Summary route: malformed, unknown, and foreign ids.
        for (actor, id) in [
            (local_board(), "not-a-uuid".to_owned()),
            (local_board(), new_id().to_string()),
            (member, {
                let foreign = seed_project(&state, other_company, "Theirs").await;
                foreign.to_string()
            }),
        ] {
            let (status, body) = summary_call(&state, actor, &id).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{id} {body}");
            assert!(body.to_string().contains("Project not found"), "{body}");
        }
        let _ = project_id;
    }

    #[tokio::test]
    async fn signed_out_callers_are_unauthorized() {
        let (router, state) = setup().await;
        let company_id = create_company(&router, "EK").await;
        let project_id = seed_project(&state, company_id, "Mine").await;
        let (status, _) = envs_call(&state, Actor::None, &company_id.to_string()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = summary_call(&state, Actor::None, &project_id.to_string()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
}
