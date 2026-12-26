//! Onboarding seed application (W4-34):
//! `POST /api/companies/{cid}/onboarding-seed` — the trusted Cloud
//! push that provisions the customer's first CEO agent and the
//! mission goal, revisioned for idempotent retry convergence.
//!
//! Real here: the two-phase provisioning (Phase A agent commits
//! independently, Phase B goal + seed row + activity in one
//! transaction), revision replay as a zero-write no-op, and the
//! in-transaction `company.onboarding_seed_applied` audit row.
//!
//! Deferred loudly: the TS `x-paperclip-cloud-*` tenant-envelope
//! actor (W4-34b) — this slice substitutes the house
//! instance-admin + cloud-managed pair; adapter/trial resolution
//! and core skill-sync config (W4-34c, substrate pins
//! `claude_local` + `{}`); post-commit lifecycle scheduling,
//! `publishActivity` fan-out, and telemetry (W4-34d); `requestHire`
//! lifecycle side rows beyond `create_agent_on`'s own effects
//! (W4-34e). The TS built-in-agent marker exclusion IS ported
//! (metadata `paperclipBuiltInAgent` predicate in the store op).
//!
//! Gate order (pinned divergence D-GATEORDER): malformed JSON 400
//! at extraction → instance admin (401/403) → cloud-managed 404 →
//! company exists (masked 404) → semantic validation 400. TS
//! validates before auth; unauthenticated + invalid body answers
//! 401 here.

use axum::Json;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_skill_test_fixtures::board_actor_id;

type HandlerResult = Result<Response, ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route(
        "/api/companies/{cid}/onboarding-seed",
        post(apply_onboarding_seed),
    )
}

struct SeedInput {
    revision: String,
    mission: Option<String>,
    agent_name: Option<String>,
    agent_role: Option<String>,
    first_task_title: Option<String>,
    first_task_details: Option<String>,
}

fn char_len(value: &str) -> usize {
    value.chars().count()
}

fn validation_error() -> ApiError {
    ApiError::bad_request("Validation error")
}

fn optional_text(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    max: usize,
) -> Result<Option<String>, ApiError> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::String(text)) if char_len(text) <= max => Ok(Some(text.clone())),
        _ => Err(validation_error()),
    }
}

fn required_text(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    min: usize,
    max: usize,
) -> Result<String, ApiError> {
    match obj.get(key) {
        Some(Value::String(text)) if (min..=max).contains(&char_len(text)) => Ok(text.clone()),
        _ => Err(validation_error()),
    }
}

fn parse_seed(body: &Value) -> Result<SeedInput, ApiError> {
    let obj = body.as_object().ok_or_else(validation_error)?;
    let revision = required_text(obj, "revision", 1, 128)?;
    let mission = optional_text(obj, "mission", 2000)?;
    let (agent_name, agent_role) = match obj.get("agent") {
        None => (None, None),
        Some(agent) => {
            let agent = agent.as_object().ok_or_else(validation_error)?;
            (
                Some(required_text(agent, "name", 1, 80)?),
                optional_text(agent, "role", 120)?,
            )
        }
    };
    let (first_task_title, first_task_details) = match obj.get("firstTask") {
        None => (None, None),
        Some(task) => {
            let task = task.as_object().ok_or_else(validation_error)?;
            (
                Some(required_text(task, "title", 1, 200)?),
                optional_text(task, "details", 2000)?,
            )
        }
    };
    Ok(SeedInput {
        revision,
        mission,
        agent_name,
        agent_role,
        first_task_title,
        first_task_details,
    })
}

fn require_cloud_managed(state: &AppState) -> Result<(), ApiError> {
    let stack_id = state
        .config
        .cloud_stack_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if state.config.cloud_managed && stack_id.is_some() {
        Ok(())
    } else {
        Err(ApiError::not_found("not_cloud_managed"))
    }
}

async fn apply_onboarding_seed(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    actor.require_instance_admin()?;
    require_cloud_managed(&state)?;
    let cid = Uuid::parse_str(raw_cid.trim()).map_err(|_| ApiError::resource_not_found())?;
    match state.store.get_company(cid).await {
        Ok(_) => {}
        Err(paperclip_db::StoreError::NotFound(_)) => {
            return Err(ApiError::resource_not_found());
        }
        Err(e) => return Err(e.into()),
    }
    let input = parse_seed(&body)?;

    let prepared_agent_id = state
        .store
        .prepare_onboarding_seed_agent(
            cid,
            &input.revision,
            input.agent_name.as_deref(),
            input.agent_role.as_deref(),
        )
        .await?;
    let actor_id = board_actor_id(&actor);
    let outcome = state
        .store
        .apply_onboarding_seed(
            cid,
            &input.revision,
            input.mission.as_deref(),
            input.agent_name.as_deref(),
            input.agent_role.as_deref(),
            input.first_task_title.as_deref(),
            input.first_task_details.as_deref(),
            prepared_agent_id,
            &actor_id,
        )
        .await?;

    Ok(Json(json!({
        "companyId": cid,
        "revision": input.revision,
        "applied": true,
        "changed": outcome.changed,
        "goalId": outcome.goal_id,
        "agentId": outcome.agent_id,
        "issueId": outcome.issue_id,
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use axum::body::to_bytes;
    use axum::http::StatusCode;
    use paperclip_db::Store;

    fn config_with(cloud: bool) -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-seed-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        crate::config::Config::from_getter(move |key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            "PAPERCLIP_CLOUD_TENANT_SERVER_TOKEN" if cloud => Some("tok".to_owned()),
            "PAPERCLIP_CLOUD_STACK_ID" if cloud => Some("stack-1".to_owned()),
            _ => None,
        })
        .expect("config")
    }

    async fn fresh_state(cloud: bool) -> AppState {
        let store = Store::connect_memory().await.expect("memory store");
        AppState::new(store, config_with(cloud))
    }

    async fn finish(result: Result<Response, ApiError>) -> (StatusCode, Value) {
        let response = result.unwrap_or_else(ApiError::into_response);
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn instance_admin() -> Actor {
        Actor::Board {
            user_id: Uuid::new_v4(),
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: true,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn plain_board() -> Actor {
        Actor::Board {
            user_id: Uuid::new_v4(),
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn agent_actor(company_id: Uuid) -> Actor {
        Actor::Agent {
            agent_id: Uuid::new_v4(),
            company_id,
            responsible_user_id: "local-board".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        }
    }

    async fn seed_company(state: &AppState, prefix: &str) -> Uuid {
        state
            .store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .expect("company")
            .id
    }

    fn full_body(revision: &str) -> Value {
        json!({
            "revision": revision,
            "mission": "Grow the company\nProfitably",
            "agent": { "name": "Ada", "role": "Chief of Staff" },
            "firstTask": { "title": "Ship it", "details": "real details" }
        })
    }

    #[tokio::test]
    async fn gate_order_admin_cloud_company_validation() {
        let state = fresh_state(true).await;
        let cid = seed_company(&state, "SDG1").await;
        let bad = json!({ "revision": 3 });
        let path = |id: Uuid| Path(id.to_string());

        // Anon + bad body: 401 before validation (D-GATEORDER pin).
        let (status, _) = finish(
            apply_onboarding_seed(
                State(state.clone()),
                Actor::None,
                path(cid),
                Json(bad.clone()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Agent actor: board fence 403.
        let (status, body) = finish(
            apply_onboarding_seed(
                State(state.clone()),
                agent_actor(cid),
                path(cid),
                Json(full_body("r1")),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "board access required");

        // Non-admin board: instance-admin 403.
        let (status, body) = finish(
            apply_onboarding_seed(
                State(state.clone()),
                plain_board(),
                path(cid),
                Json(full_body("r1")),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "Instance admin required");

        // Admin + missing company: masked 404 before validation.
        let (status, _) = finish(
            apply_onboarding_seed(
                State(state.clone()),
                instance_admin(),
                path(Uuid::new_v4()),
                Json(bad.clone()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Admin + bad body + real company: semantic 400.
        let (status, body) = finish(
            apply_onboarding_seed(State(state.clone()), instance_admin(), path(cid), Json(bad))
                .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "Validation error");

        // Non-cloud instance: 404 not_cloud_managed after admin.
        let dry = fresh_state(false).await;
        let cid2 = seed_company(&dry, "SDG2").await;
        let (status, body) = finish(
            apply_onboarding_seed(
                State(dry),
                instance_admin(),
                path(cid2),
                Json(full_body("r1")),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "not_cloud_managed");
    }

    #[tokio::test]
    async fn bounds_matrix() {
        let state = fresh_state(true).await;
        let cid = seed_company(&state, "SDB1").await;
        let admin = instance_admin();
        let cases: Vec<Value> = vec![
            json!({}),
            json!({ "revision": "" }),
            json!({ "revision": "x".repeat(129) }),
            json!({ "revision": "r", "mission": "x".repeat(2001) }),
            json!({ "revision": "r", "mission": 3 }),
            json!({ "revision": "r", "mission": null }),
            json!({ "revision": "r", "agent": { "role": "x" } }),
            json!({ "revision": "r", "agent": { "name": "x".repeat(81) } }),
            json!({ "revision": "r", "agent": { "name": "A", "role": "x".repeat(121) } }),
            json!({ "revision": "r", "firstTask": { "details": "d" } }),
            json!({ "revision": "r", "firstTask": { "title": "x".repeat(201) } }),
            json!({
                "revision": "r",
                "firstTask": { "title": "T", "details": "x".repeat(2001) }
            }),
            json!({ "revision": "r", "agent": null }),
        ];
        for body in cases {
            let (status, resp) = finish(
                apply_onboarding_seed(
                    State(state.clone()),
                    admin.clone(),
                    Path(cid.to_string()),
                    Json(body),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
        }
        // Boundary-valid lengths pass (2000-char mission, 128 revision).
        let (status, body) = finish(
            apply_onboarding_seed(
                State(state.clone()),
                admin,
                Path(cid.to_string()),
                Json(json!({
                    "revision": "x".repeat(128),
                    "mission": "x".repeat(2000)
                })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn happy_apply_replay_and_revision_change() {
        let state = fresh_state(true).await;
        let cid = seed_company(&state, "SDH1").await;
        let admin = instance_admin();

        let (status, body) = finish(
            apply_onboarding_seed(
                State(state.clone()),
                admin.clone(),
                Path(cid.to_string()),
                Json(full_body("rev-1")),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["companyId"], cid.to_string());
        assert_eq!(body["revision"], "rev-1");
        assert_eq!(body["applied"], true);
        assert_eq!(body["changed"], true);
        assert_eq!(body["issueId"], Value::Null);
        let goal_id: Uuid = serde_json::from_value(body["goalId"].clone()).expect("goalId");
        let agent_id: Uuid = serde_json::from_value(body["agentId"].clone()).expect("agentId");

        let agent = state.store.get_agent(agent_id).await.expect("agent");
        assert_eq!(agent.name, "Ada");
        assert_eq!(agent.title.as_deref(), Some("Chief of Staff"));
        let goal = state.store.get_goal(goal_id).await.expect("goal");
        assert_eq!(goal.title, "Grow the company");
        assert_eq!(goal.description.as_deref(), Some("Profitably"));

        // Replay: same revision, different body — stored ids verbatim.
        let mut replay_body = full_body("rev-1");
        replay_body["mission"] = json!("Completely different");
        let (status, body) = finish(
            apply_onboarding_seed(
                State(state.clone()),
                admin.clone(),
                Path(cid.to_string()),
                Json(replay_body),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["changed"], false);
        assert_eq!(body["goalId"], goal_id.to_string());
        assert_eq!(body["agentId"], agent_id.to_string());

        // Revision change: in-place re-apply, same ids.
        let (status, body) = finish(
            apply_onboarding_seed(
                State(state.clone()),
                admin,
                Path(cid.to_string()),
                Json(full_body("rev-2")),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["changed"], true);
        assert_eq!(body["goalId"], goal_id.to_string());
        assert_eq!(body["agentId"], agent_id.to_string());
    }

    #[tokio::test]
    async fn revision_only_first_apply() {
        let state = fresh_state(true).await;
        let cid = seed_company(&state, "SDR1").await;
        let (status, body) = finish(
            apply_onboarding_seed(
                State(state.clone()),
                instance_admin(),
                Path(cid.to_string()),
                Json(json!({ "revision": "only-rev" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["changed"], true);
        assert_eq!(body["goalId"], Value::Null);
        assert_eq!(body["agentId"], Value::Null);
        let row = state
            .store
            .get_company_onboarding_seed(cid)
            .await
            .expect("seed get")
            .expect("seed row");
        assert_eq!(row.mission, None);
    }

    #[tokio::test]
    async fn no_first_agent_has_an_adapter_that_is_switched_off() {
        let state = fresh_state(true).await;
        let cid = seed_company(&state, "SDO1").await;
        let store = &state.store;
        store
            .switch_adapter("claude_local", true, "admin")
            .await
            .unwrap();
        let seeds = || {
            let at = Path(cid.to_string());
            let body = Json(full_body("r1"));
            apply_onboarding_seed(State(state.clone()), instance_admin(), at, body)
        };
        assert_eq!(finish(seeds().await).await.0, StatusCode::CONFLICT);
        assert!(store.list_agents(cid).await.unwrap().is_empty());
        store
            .switch_adapter("claude_local", false, "admin")
            .await
            .unwrap();
        assert_eq!(finish(seeds().await).await.0, StatusCode::OK);
    }
}
