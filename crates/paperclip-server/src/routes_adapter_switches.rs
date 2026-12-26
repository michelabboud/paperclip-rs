//! What an administrator does with adapters (P108; TS `routes/adapters.ts`):
//! switching a kind off for new agents. Adapters of others are packages of
//! JavaScript that TS loads into its server. This one loads no code, and says
//! so. Plan: `docs/plans/parity/p108-adapters.md`.

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, patch, post};
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::Actor;
use crate::config::ADAPTERS_HIDDEN;
use crate::error::ApiError;
use crate::routes_adapters::{CONCRETE_TYPES, catalog_entry};
use crate::routes_issues::board_user_id;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/adapters/install", post(install))
        .route(
            "/api/adapters/{type}",
            get(read_one).patch(switch).delete(remove),
        )
        .route("/api/adapters/{type}/override", patch(pause))
        .route("/api/adapters/{type}/reload", post(reload))
        .route("/api/adapters/{type}/reinstall", post(reinstall))
        .route("/api/adapters/{type}/ui-parser.js", get(ui_parser))
}

type Answer = Result<Json<Value>, ApiError>;

/// Why new agents cannot have this kind here, if they cannot.
pub(crate) fn why_not_offered(adapter: &str, disabled: &BTreeSet<String>) -> Option<String> {
    if !disabled.contains(adapter) {
        return None;
    }
    let left = CONCRETE_TYPES
        .iter()
        .filter(|one| !disabled.contains(**one));
    let left: Vec<_> = left.copied().collect();
    let left = match left.is_empty() {
        true => "(none configured)".to_owned(),
        false => left.join(", "),
    };
    Some(format!(
        "Adapter \"{adapter}\" is not available on this instance. Available adapters: {left}"
    ))
}

/// See that new agents can have this kind here. Every way in which an agent is
/// made or gets another kind asks this.
pub(crate) async fn require_offered(state: &AppState, adapter: &str) -> Result<(), ApiError> {
    let disabled = state.store.disabled_adapters().await?;
    match why_not_offered(adapter, &disabled) {
        Some(why) => Err(ApiError::validation(why)),
        None => Ok(()),
    }
}

fn refused(code: &str, why: &str) -> ApiError {
    ApiError::detailed(StatusCode::FORBIDDEN, why, code, json!({ "code": code }))
}

fn may_manage(state: &AppState, actor: &Actor) -> Result<(), ApiError> {
    actor.require_instance_admin()?;
    if state.config.general_hidden_fields.contains(ADAPTERS_HIDDEN) {
        return Err(refused(
            "settings_operator_managed",
            "Adapter management is managed by the hosting operator on this instance",
        ));
    }
    Ok(())
}

/// The same for what would bring in the code of others.
fn may_bring_code(state: &AppState, actor: &Actor) -> Result<(), ApiError> {
    actor.require_instance_admin()?;
    if state.config.cloud_managed {
        return Err(refused(
            "adapter_install_platform_managed",
            "Adapter installation is platform-managed on cloud-managed instances",
        ));
    }
    may_manage(state, actor)
}

fn is_built_in(adapter: &str) -> bool {
    CONCRETE_TYPES.contains(&adapter)
}

fn unknown(adapter: &str) -> ApiError {
    ApiError::not_found(format!("Adapter \"{adapter}\" is not registered."))
}

fn not_from_outside(adapter: &str) -> ApiError {
    ApiError::not_found(format!(
        "Adapter \"{adapter}\" is not an externally installed adapter."
    ))
}

async fn read_one(
    State(state): State<AppState>,
    actor: Actor,
    Path(adapter): Path<String>,
) -> Answer {
    actor.require_board_org_access()?;
    if !is_built_in(&adapter) {
        return Err(unknown(&adapter));
    }
    let disabled = state.store.disabled_adapters().await?;
    let is_disabled = disabled.contains(&adapter);
    Ok(Json(catalog_entry(
        &adapter,
        &state.adapter_models,
        is_disabled,
    )))
}

/// Switch a kind off for new agents, or on again. Agents that have it go on.
async fn switch(
    State(state): State<AppState>,
    actor: Actor,
    Path(adapter): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    may_manage(&state, &actor)?;
    let disabled = body["disabled"].as_bool().ok_or_else(|| {
        ApiError::bad_request("Request body must include { \"disabled\": true|false }.")
    })?;
    if !is_built_in(&adapter) {
        return Err(unknown(&adapter));
    }
    let person = board_user_id(&actor);
    let changed = state.store.switch_adapter(&adapter, disabled, &person);
    let changed = changed.await?;
    if changed {
        tracing::info!(adapter, disabled, "adapter switched");
    }
    Ok(Json(
        json!({ "type": adapter, "disabled": disabled, "changed": changed }),
    ))
}

async fn install(State(state): State<AppState>, actor: Actor, Json(body): Json<Value>) -> Answer {
    may_bring_code(&state, &actor)?;
    let package = body["packageName"].as_str().unwrap_or_default();
    if package.trim().is_empty() {
        return Err(ApiError::bad_request(
            "packageName is required and must be a string.",
        ));
    }
    let code = "adapter_code_not_supported";
    Err(ApiError::detailed(
        StatusCode::UNPROCESSABLE_ENTITY,
        "This server works with the adapters that are built into it, and loads no others.",
        code,
        json!({ "code": code }),
    ))
}

async fn remove(
    State(state): State<AppState>,
    actor: Actor,
    Path(adapter): Path<String>,
) -> Answer {
    may_bring_code(&state, &actor)?;
    if is_built_in(&adapter) {
        return Err(ApiError::forbidden(format!(
            "Cannot remove built-in adapter \"{adapter}\"."
        )));
    }
    Err(unknown(&adapter))
}

/// Nothing takes the place of a built-in adapter here, so nothing is paused.
async fn pause(
    State(state): State<AppState>,
    actor: Actor,
    Path(adapter): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    may_bring_code(&state, &actor)?;
    let paused = body["paused"].as_bool().ok_or_else(|| {
        ApiError::bad_request("\"paused\" (boolean) is required in request body.")
    })?;
    if !is_built_in(&adapter) {
        return Err(ApiError::bad_request(format!(
            "Type \"{adapter}\" is not a builtin adapter."
        )));
    }
    Ok(Json(
        json!({ "type": adapter, "paused": paused, "changed": false }),
    ))
}

async fn reload(
    State(state): State<AppState>,
    actor: Actor,
    Path(adapter): Path<String>,
) -> Answer {
    may_bring_code(&state, &actor)?;
    if is_built_in(&adapter) {
        return Err(ApiError::bad_request("Cannot reload built-in adapter."));
    }
    Err(not_from_outside(&adapter))
}

async fn reinstall(
    State(state): State<AppState>,
    actor: Actor,
    Path(adapter): Path<String>,
) -> Answer {
    may_bring_code(&state, &actor)?;
    if is_built_in(&adapter) {
        return Err(ApiError::bad_request("Cannot reinstall built-in adapter."));
    }
    Err(not_from_outside(&adapter))
}

/// Only adapters of others bring one.
async fn ui_parser(actor: Actor, Path(adapter): Path<String>) -> Answer {
    actor.require_board_org_access()?;
    Err(ApiError::not_found(format!(
        "No UI parser available for adapter \"{adapter}\"."
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_core::create_agent;
    use crate::routes_summary_slots::tests::{World, status_of};

    /// Whoever set up the server.
    fn operator(w: &World) -> Actor {
        let mut actor = w.ann.clone();
        if let Actor::Board { instance_admin, .. } = &mut actor {
            *instance_admin = true;
        }
        actor
    }

    async fn turns(w: &World, by: &Actor, adapter: &str, body: Value) -> Answer {
        let at = Path(adapter.to_owned());
        switch(State(w.state.clone()), by.clone(), at, Json(body)).await
    }

    async fn is_off(w: &World, adapter: &str) -> Value {
        let state = State(w.state.clone());
        let one = read_one(state, w.ben.clone(), Path(adapter.to_owned())).await;
        one.unwrap().0["disabled"].clone()
    }

    #[tokio::test]
    async fn new_agents_do_not_get_what_is_switched_off() {
        let w = World::new().await;
        let admin = operator(&w);
        let hires = |name: &str| {
            let at = Path(w.company.to_string());
            let body = json!({ "name": name, "adapterType": "codex_local" });
            create_agent(State(w.state.clone()), w.ann.clone(), at, Json(body))
        };
        assert_eq!(status_of(hires("One").await), 200);
        let off = json!({ "disabled": true });
        let told = turns(&w, &admin, "codex_local", off.clone()).await;
        assert_eq!(told.unwrap().0["changed"], true);
        let told = turns(&w, &admin, "codex_local", off).await;
        assert_eq!(told.unwrap().0["changed"], false);
        assert_eq!(is_off(&w, "codex_local").await, true);
        assert_eq!(is_off(&w, "claude_local").await, false);
        assert_eq!(status_of(hires("Two").await), 422);
        let noted: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log WHERE action = 'instance.adapter.updated'",
        )
        .fetch_one(w.state.store.pool())
        .await
        .unwrap();
        assert_eq!(noted, 1);
        let on = json!({ "disabled": false });
        assert_eq!(status_of(turns(&w, &admin, "codex_local", on).await), 200);
        assert_eq!(status_of(hires("Two").await), 200);
    }

    #[tokio::test]
    async fn only_administrators_switch_adapters() {
        let w = World::new().await;
        let admin = operator(&w);
        let off = json!({ "disabled": true });
        for by in [&w.ann, &w.ben, &w.agent_in(None)] {
            let told = turns(&w, by, "codex_local", off.clone()).await;
            assert_eq!(status_of(told), 403);
        }
        assert_eq!(status_of(turns(&w, &admin, "other", off).await), 404);
        let unsaid = json!({ "disabled": "yes" });
        let told = turns(&w, &admin, "codex_local", unsaid).await;
        assert_eq!(status_of(told), 400);
        assert_eq!(is_off(&w, "codex_local").await, false);
    }

    #[tokio::test]
    async fn no_code_of_others_is_loaded() {
        let w = World::new().await;
        let admin = operator(&w);
        let state = || State(w.state.clone());
        let named = |adapter: &str| Path(adapter.to_owned());
        let package = json!({ "packageName": "some-adapter" });
        for (by, status) in [(&w.ann, 403), (&admin, 422)] {
            let told = install(state(), by.clone(), Json(package.clone())).await;
            assert_eq!(status_of(told), status);
        }
        for (adapter, statuses) in [("codex_local", [403, 400, 400]), ("other", [404, 404, 404])] {
            let told = [
                remove(state(), admin.clone(), named(adapter)).await,
                reload(state(), admin.clone(), named(adapter)).await,
                reinstall(state(), admin.clone(), named(adapter)).await,
            ];
            assert_eq!(told.map(status_of), statuses, "{adapter}");
        }
        let body = Json(json!({ "paused": true }));
        let told = pause(state(), admin.clone(), named("codex_local"), body).await;
        assert_eq!(told.unwrap().0["changed"], false);
    }
}
