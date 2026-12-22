//! Prompt injection prevention settings (W3-42): the four
//! `/api/companies/{cid}/prompt-injection-prevention` routes over
//! migration 0103.
//!
//! Substrate only. Settings GET/PUT are real (masked GET read,
//! full-replace PUT upsert, `prompt_injection_prevention.configured`
//! activity). Live transport is deferred loudly to W3-42b and the
//! handlers below are inert after the gates: the OpenRouter model
//! catalog fetch answers the TS-shaped loud 503
//! (`openrouter_catalog_unavailable`, zero fetches/writes) and the
//! classifier test probe answers the TS first-sample unavailable
//! body with HTTP 200 (zero invocation rows/fetches). The
//! `choices()` list, the shared-connection selector, and credential
//! resolution need the W5-20 AI-connections substrate: until then
//! `choices` is `[]`, enabled/changed-id saves fail closed with the
//! TS 422 `connection_unavailable`, and `canManage` approximates
//! TS `canManageAiConnections` as board + active membership +
//! non-viewer role.
//!
//! Gate order (pinned divergence D-GATEORDER): auth runs inside the
//! handler before semantic schema validation (TS validates first);
//! malformed JSON still 400s at extraction. Foreign companies are
//! masked 404 by the house company fence.

use std::time::Instant;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::routes_skill_test_fixtures::board_actor_id;

type HandlerResult = Result<Response, ApiError>;

const DEFAULT_MODEL: &str = "openai/gpt-oss-safeguard-20b";
const PREFIX_REFINE: &str = "Use an OpenRouter API model ID without the openrouter/ prefix";
const ENABLED_REFINE: &str = "Choose a shared OpenRouter connection before enabling model checks";

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/prompt-injection-prevention",
            get(get_settings).put(put_settings),
        )
        .route(
            "/api/companies/{cid}/prompt-injection-prevention/models",
            get(list_models),
        )
        .route(
            "/api/companies/{cid}/prompt-injection-prevention/test",
            post(run_test),
        )
}

fn settings_view(
    company_id: Uuid,
    enabled: bool,
    connection_id: Option<Uuid>,
    grant_id: Option<Uuid>,
    model: &str,
) -> Value {
    json!({
        "companyId": company_id,
        "enabled": enabled,
        "connectionId": connection_id,
        "grantId": grant_id,
        "model": model,
    })
}

/// House fence: 401 anon → 404 masked foreign company → 403 agent.
fn gate(actor: &Actor, company_id: Uuid) -> Result<(), ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    if !actor.can_access_company(company_id) {
        return Err(ApiError::resource_not_found());
    }
    actor.require_board()
}

/// TS `canManageAiConnections` approximation (no W5-20 evaluator):
/// board actor with an active non-viewer membership in the company.
/// The implicit local board manages everything.
async fn can_manage(state: &AppState, actor: &Actor, company_id: Uuid) -> bool {
    let Actor::Board {
        user_id, source, ..
    } = actor
    else {
        return false;
    };
    if !actor.has_company_membership(company_id) {
        return false;
    }
    if *source == BoardSource::LocalImplicit {
        return true;
    }
    match state
        .store
        .get_active_user_company_role(company_id, *user_id)
        .await
    {
        Ok(Some(role)) => role.as_deref() != Some("viewer"),
        _ => false,
    }
}

async fn require_manage(state: &AppState, actor: &Actor, company_id: Uuid) -> Result<(), ApiError> {
    if can_manage(state, actor, company_id).await {
        Ok(())
    } else {
        Err(ApiError::forbidden("Forbidden"))
    }
}

fn parse_company(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw.trim()).map_err(|_| ApiError::resource_not_found())
}

async fn get_settings(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_cid): Path<String>,
) -> HandlerResult {
    let cid = parse_company(&raw_cid)?;
    gate(&actor, cid)?;
    if !can_manage(&state, &actor, cid).await {
        return Ok(Json(json!({
            "canManage": false,
            "settings": null,
            "choices": [],
        }))
        .into_response());
    }
    let view = match state
        .store
        .get_prompt_injection_prevention_settings(cid)
        .await?
    {
        Some(row) => settings_view(
            cid,
            row.enabled,
            row.connection_id,
            row.grant_id,
            &row.model,
        ),
        None => settings_view(cid, false, None, None, DEFAULT_MODEL),
    };
    Ok(Json(json!({
        "canManage": true,
        "settings": view,
        "choices": [],
    }))
    .into_response())
}

struct SettingsInput {
    enabled: bool,
    connection_id: Option<Uuid>,
    grant_id: Option<Uuid>,
    model: String,
}

fn parse_uuid_or_null(
    body: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<Uuid>, ApiError> {
    let value = body
        .get(key)
        .ok_or_else(|| ApiError::bad_request(format!("{key} is required")))?;
    match value {
        Value::Null => Ok(None),
        Value::String(raw) => Uuid::parse_str(raw.trim())
            .map(Some)
            .map_err(|_| ApiError::bad_request(format!("{key} must be a uuid or null"))),
        _ => Err(ApiError::bad_request(format!(
            "{key} must be a uuid or null"
        ))),
    }
}

fn parse_settings(body: &Value) -> Result<SettingsInput, ApiError> {
    let obj = body
        .as_object()
        .ok_or_else(|| ApiError::bad_request("settings must be an object"))?;
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "enabled" | "connectionId" | "grantId" | "model"
        ) {
            return Err(ApiError::bad_request(format!("unknown field: {key}")));
        }
    }
    let enabled = obj
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(|| ApiError::bad_request("enabled is required and must be a boolean"))?;
    let connection_id = parse_uuid_or_null(obj, "connectionId")?;
    let grant_id = parse_uuid_or_null(obj, "grantId")?;
    let raw_model = obj
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("model is required and must be a string"))?;
    let model = raw_model.trim().to_owned();
    if model.is_empty() || model.chars().count() > 256 {
        return Err(ApiError::bad_request(
            "model must be between 1 and 256 characters",
        ));
    }
    if model.starts_with("openrouter/") {
        return Err(ApiError::bad_request(PREFIX_REFINE));
    }
    if connection_id.is_none() != grant_id.is_none() {
        return Err(ApiError::bad_request(
            "connectionId and grantId must both be set or both be null",
        ));
    }
    if enabled && connection_id.is_none() {
        return Err(ApiError::bad_request(ENABLED_REFINE));
    }
    Ok(SettingsInput {
        enabled,
        connection_id,
        grant_id,
        model,
    })
}

async fn put_settings(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let cid = parse_company(&raw_cid)?;
    gate(&actor, cid)?;
    require_manage(&state, &actor, cid).await?;
    let input = parse_settings(&body)?;

    let previous = state
        .store
        .get_prompt_injection_prevention_settings(cid)
        .await?;
    // Selector skip condition (TS `disabling`): null-id saves and
    // unchanged-id disabling saves persist; anything else carrying
    // ids fails closed until W5-20 (no selector substrate).
    let (prev_conn, prev_grant) = match &previous {
        Some(row) => (row.connection_id, row.grant_id),
        None => (None, None),
    };
    let persist = (input.connection_id.is_none() && input.grant_id.is_none())
        || (!input.enabled && input.connection_id == prev_conn && input.grant_id == prev_grant);
    if !persist {
        return Err(ApiError::detailed(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Shared AI connection unavailable",
            "connection_unavailable",
            json!({}),
        ));
    }

    let row = state
        .store
        .upsert_prompt_injection_prevention_settings(
            cid,
            input.connection_id,
            input.grant_id,
            input.enabled,
            &input.model,
        )
        .await?;
    let actor_id = board_actor_id(&actor);
    state
        .store
        .log_activity(
            cid,
            "user",
            &actor_id,
            "prompt_injection_prevention.configured",
            "company",
            &cid.to_string(),
            None,
            None,
            &json!({
                "enabled": input.enabled,
                "connectionId": input.connection_id,
                "grantId": input.grant_id,
                "model": input.model,
            }),
        )
        .await?;
    Ok(Json(settings_view(
        cid,
        row.enabled,
        row.connection_id,
        row.grant_id,
        &row.model,
    ))
    .into_response())
}

async fn list_models(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_cid): Path<String>,
) -> HandlerResult {
    let cid = parse_company(&raw_cid)?;
    gate(&actor, cid)?;
    require_manage(&state, &actor, cid).await?;
    // Inert until W3-42b: the public OpenRouter catalog fetch is
    // live transport. TS already owns this 503 wire shape.
    Err(ApiError::detailed(
        StatusCode::SERVICE_UNAVAILABLE,
        "Could not load OpenRouter models. Retry or enter a model ID manually.",
        "openrouter_catalog_unavailable",
        json!({}),
    ))
}

async fn run_test(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let started = Instant::now();
    let cid = parse_company(&raw_cid)?;
    gate(&actor, cid)?;
    require_manage(&state, &actor, cid).await?;
    // Strict `{}` body (TS): any key is a validation error.
    let is_empty_object = body.as_object().is_some_and(|obj| obj.is_empty());
    if !is_empty_object {
        return Err(ApiError::bad_request("Validation error"));
    }
    // Inert until W3-42b: mirrors TS first-sample unavailable
    // (break after the first non-classified sample), never a 5xx.
    Ok(Json(json!({
        "passed": false,
        "samples": [{
            "name": "Benign source code",
            "expectedViolation": false,
            "actualViolation": null,
            "passed": false,
            "durationMs": started.elapsed().as_millis(),
            "reason": "connection_unavailable",
        }],
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use axum::body::to_bytes;
    use paperclip_db::Store;

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-pip-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn fresh_state() -> AppState {
        let store = Store::connect_memory().await.expect("memory store");
        AppState::new(store, local_config())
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

    fn agent_actor(company_id: Uuid) -> Actor {
        Actor::Agent {
            agent_id: Uuid::new_v4(),
            company_id,
            responsible_user_id: "local-board".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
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

    async fn seed_company(state: &AppState, prefix: &str) -> Uuid {
        state
            .store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .expect("company")
            .id
    }

    fn path(cid: Uuid) -> Path<String> {
        Path(cid.to_string())
    }

    #[tokio::test]
    async fn gate_matrix_auth_first_and_masks() {
        let state = fresh_state().await;
        let cid = seed_company(&state, "PIPG").await;
        let bad = json!({ "bogus": 1 });

        // Anon: 401 before semantic validation (D-GATEORDER pin).
        let (status, _) =
            finish(get_settings(State(state.clone()), Actor::None, path(cid)).await).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = finish(
            put_settings(
                State(state.clone()),
                Actor::None,
                path(cid),
                Json(bad.clone()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Agent of this company: board fence 403 on GET.
        let (status, _) =
            finish(get_settings(State(state.clone()), agent_actor(cid), path(cid)).await).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Foreign board member: masked 404.
        let foreign = seed_company(&state, "PIPF").await;
        let outsider = session_board(
            member_with_role(&state, foreign, "owner", "Outsider").await,
            vec![foreign],
        );
        let (status, _) =
            finish(get_settings(State(state.clone()), outsider, path(cid)).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Viewer: GET soft-masks; PUT/models/test hard 403 Forbidden.
        let viewer = session_board(
            member_with_role(&state, cid, "viewer", "Viewer").await,
            vec![cid],
        );
        let (status, body) =
            finish(get_settings(State(state.clone()), viewer.clone(), path(cid)).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({"canManage": false, "settings": null, "choices": []})
        );

        let valid = json!({
            "enabled": false, "connectionId": null, "grantId": null, "model": "custom/model"
        });
        let (status, body) = finish(
            put_settings(State(state.clone()), viewer.clone(), path(cid), Json(valid)).await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "Forbidden");

        let (status, _) =
            finish(list_models(State(state.clone()), viewer.clone(), path(cid)).await).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) =
            finish(run_test(State(state.clone()), viewer, path(cid), Json(json!({}))).await).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn defaults_no_insert_trim_and_persist() {
        let state = fresh_state().await;
        let cid = seed_company(&state, "PIPD").await;
        let manager = session_board(
            member_with_role(&state, cid, "owner", "Manager").await,
            vec![cid],
        );

        let (status, body) =
            finish(get_settings(State(state.clone()), manager.clone(), path(cid)).await).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["canManage"], true);
        assert_eq!(body["settings"]["model"], DEFAULT_MODEL);
        assert_eq!(body["settings"]["enabled"], false);
        assert_eq!(body["settings"]["connectionId"], Value::Null);
        assert_eq!(body["choices"], json!([]));
        // The read must not insert a row.
        assert!(
            state
                .store
                .get_prompt_injection_prevention_settings(cid)
                .await
                .expect("store get")
                .is_none()
        );

        // Manager + bad body: semantic 400 comes after auth (passes
        // gates, fails schema).
        let (status, _) = finish(
            put_settings(
                State(state.clone()),
                manager.clone(),
                path(cid),
                Json(json!({})),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Null-id disabled save persists; model trimmed; bare settings.
        let (status, body) = finish(
            put_settings(
                State(state.clone()),
                manager.clone(),
                path(cid),
                Json(json!({
                    "enabled": false,
                    "connectionId": null,
                    "grantId": null,
                    "model": "  custom/model  "
                })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["model"], "custom/model");
        assert!(body.get("canManage").is_none(), "bare settings: {body}");

        let row = state
            .store
            .get_prompt_injection_prevention_settings(cid)
            .await
            .expect("store get")
            .expect("row persisted");
        assert_eq!(row.model, "custom/model");
    }

    #[tokio::test]
    async fn schema_rejects_exact_strings() {
        let state = fresh_state().await;
        let cid = seed_company(&state, "PIPS").await;
        let manager = session_board(
            member_with_role(&state, cid, "owner", "Manager").await,
            vec![cid],
        );
        let conn = Uuid::new_v4();
        let grant = Uuid::new_v4();
        let cases: Vec<(Value, Option<&str>)> = vec![
            (
                json!({"enabled": true, "connectionId": null, "grantId": null, "model": "m"}),
                Some(ENABLED_REFINE),
            ),
            (
                json!({"enabled": false, "connectionId": null, "grantId": grant, "model": "m"}),
                None,
            ),
            (
                json!({"enabled": false, "connectionId": conn, "grantId": null, "model": "m"}),
                None,
            ),
            (
                json!({"enabled": false, "connectionId": null, "grantId": null,
                       "model": "openrouter/openai/model"}),
                Some(PREFIX_REFINE),
            ),
            (
                json!({"enabled": false, "connectionId": null, "grantId": null,
                       "model": "m", "policy": "x"}),
                None,
            ),
            (
                json!({"enabled": false, "connectionId": null, "grantId": null,
                       "model": "m", "sponsored": true}),
                None,
            ),
            (
                json!({"enabled": false, "connectionId": "not-a-uuid", "grantId": null,
                       "model": "m"}),
                None,
            ),
            (
                json!({"enabled": false, "connectionId": null, "grantId": null,
                       "model": "   "}),
                None,
            ),
            (
                json!({"enabled": false, "connectionId": null, "grantId": null,
                       "model": "x".repeat(257)}),
                None,
            ),
        ];
        for (body, exact) in cases {
            let (status, resp) = finish(
                put_settings(State(state.clone()), manager.clone(), path(cid), Json(body)).await,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
            if let Some(msg) = exact {
                assert_eq!(resp["error"], msg, "{resp}");
            }
        }
        // Nothing persisted through the rejects.
        assert!(
            state
                .store
                .get_prompt_injection_prevention_settings(cid)
                .await
                .expect("store get")
                .is_none()
        );
    }

    #[tokio::test]
    async fn selector_fail_closed_422_and_disabling_persists() {
        let state = fresh_state().await;
        let cid = seed_company(&state, "PIPX").await;
        let manager = session_board(
            member_with_role(&state, cid, "admin", "Manager").await,
            vec![cid],
        );
        let conn = Uuid::new_v4();
        let grant = Uuid::new_v4();

        // Id-carrying save with no previous row: fail closed.
        let (status, body) = finish(
            put_settings(
                State(state.clone()),
                manager.clone(),
                path(cid),
                Json(json!({
                    "enabled": false, "connectionId": conn, "grantId": grant, "model": "m"
                })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "Shared AI connection unavailable");
        assert_eq!(body["code"], "connection_unavailable");
        assert!(
            state
                .store
                .get_prompt_injection_prevention_settings(cid)
                .await
                .expect("store get")
                .is_none(),
            "422 must not write a row"
        );

        // Seed a stored binding directly, then the disabling save
        // with unchanged ids persists.
        state
            .store
            .upsert_prompt_injection_prevention_settings(cid, Some(conn), Some(grant), true, "m")
            .await
            .expect("seed binding");
        let (status, body) = finish(
            put_settings(
                State(state.clone()),
                manager.clone(),
                path(cid),
                Json(json!({
                    "enabled": false, "connectionId": conn, "grantId": grant, "model": "m2"
                })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Changed ids while disabling: fail closed again.
        let (status, _) = finish(
            put_settings(
                State(state.clone()),
                manager.clone(),
                path(cid),
                Json(json!({
                    "enabled": false,
                    "connectionId": Uuid::new_v4(),
                    "grantId": grant,
                    "model": "m2"
                })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn models_503_and_test_unavailable_are_inert() {
        let state = fresh_state().await;
        let cid = seed_company(&state, "PIPI").await;
        let manager = session_board(
            member_with_role(&state, cid, "owner", "Manager").await,
            vec![cid],
        );

        let (status, body) =
            finish(list_models(State(state.clone()), manager.clone(), path(cid)).await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(
            body["error"],
            "Could not load OpenRouter models. Retry or enter a model ID manually."
        );
        assert_eq!(body["code"], "openrouter_catalog_unavailable");

        let (status, body) = finish(
            run_test(
                State(state.clone()),
                manager.clone(),
                path(cid),
                Json(json!({})),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["passed"], false);
        let samples = body["samples"].as_array().expect("samples");
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0]["name"], "Benign source code");
        assert_eq!(samples[0]["expectedViolation"], false);
        assert_eq!(samples[0]["actualViolation"], Value::Null);
        assert_eq!(samples[0]["passed"], false);
        assert_eq!(samples[0]["reason"], "connection_unavailable");
        assert!(samples[0]["durationMs"].is_number());

        // Strict {} body: any key 400s (after gates).
        let (status, _) = finish(
            run_test(
                State(state.clone()),
                manager,
                path(cid),
                Json(json!({"prompt": "x"})),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Inert: zero writes across models/test.
        assert!(
            state
                .store
                .get_prompt_injection_prevention_settings(cid)
                .await
                .expect("store get")
                .is_none()
        );
    }
}
