//! Plugin host endpoints (Phase 4 contract section 7.1/7.4).
//!
//! `GET /api/plugins` discovers from the configured plugin dir
//! (empty when unset — nothing spawns), start/stop/restart drive
//! the worker lifecycle, and `/api/plugins/{id}/api/{*path}`
//! forwards to the running worker's `handleApiRequest` — only
//! when the manifest declared `apiRoutes` and the worker
//! advertised the method, never a host-synthesized response. All
//! handlers are board-gated via [`Actor::require_board`]; there is
//! no auth exemption for these paths.

use std::collections::HashMap;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::plugin_worker::{PluginApiRequest, PluginError, is_credential_header};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/plugins", get(list_plugins))
        .route("/api/plugins/{id}/start", post(start_plugin))
        .route("/api/plugins/{id}/stop", post(stop_plugin))
        .route("/api/plugins/{id}/restart", post(restart_plugin))
        .route(
            "/api/plugins/{id}/api/{*path}",
            get(proxy_api_get).post(proxy_api_post),
        )
        .route(
            "/api/plugins/{id}/api",
            get(proxy_api_root_get).post(proxy_api_root_post),
        )
}

fn plugin_error(err: PluginError) -> ApiError {
    match err {
        PluginError::NotFound(msg) => ApiError::not_found(msg),
        PluginError::ApiNotDeclared(msg) => ApiError::not_found(msg),
        PluginError::NotRunning(msg) => ApiError::conflict(msg),
        other => ApiError::internal(other.to_string()),
    }
}

async fn list_plugins(
    State(state): State<AppState>,
    actor: Actor,
) -> Result<Json<Value>, ApiError> {
    actor.require_board()?;
    let manifests = state.plugins.discover().await.map_err(plugin_error)?;
    let mut entries = Vec::with_capacity(manifests.len());
    for manifest in manifests {
        let worker_state = state.plugins.state(&manifest.id).await;
        entries.push(json!({
            "id": manifest.id,
            "apiVersion": manifest.api_version,
            "capabilities": manifest.capabilities,
            "apiRoutes": manifest.api_routes,
            "state": worker_state.map(|s| s.as_str()),
        }));
    }
    Ok(Json(Value::Array(entries)))
}

async fn lifecycle(
    state: &AppState,
    actor: &Actor,
    id: &str,
    action: &str,
) -> Result<Json<Value>, ApiError> {
    actor.require_board()?;
    let result = match action {
        "start" => state.plugins.start(id).await,
        "stop" => state.plugins.stop(id).await,
        _ => state.plugins.restart(id).await,
    };
    result.map_err(plugin_error)?;
    let worker_state = state.plugins.state(id).await;
    Ok(Json(json!({
        "id": id,
        "state": worker_state.map(|s| s.as_str()),
    })))
}

async fn start_plugin(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    lifecycle(&state, &actor, &id, "start").await
}

async fn stop_plugin(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    lifecycle(&state, &actor, &id, "stop").await
}

async fn restart_plugin(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    lifecycle(&state, &actor, &id, "restart").await
}

async fn proxy_api_root_get(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    proxy_inner(ProxyArgs {
        state,
        actor,
        method: "GET",
        id,
        path: String::new(),
        query,
        headers,
        body,
    })
    .await
}

async fn proxy_api_root_post(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    proxy_inner(ProxyArgs {
        state,
        actor,
        method: "POST",
        id,
        path: String::new(),
        query,
        headers,
        body,
    })
    .await
}

async fn proxy_api_get(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, path)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    proxy_inner(ProxyArgs {
        state,
        actor,
        method: "GET",
        id,
        path,
        query,
        headers,
        body,
    })
    .await
}

async fn proxy_api_post(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, path)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    proxy_inner(ProxyArgs {
        state,
        actor,
        method: "POST",
        id,
        path,
        query,
        headers,
        body,
    })
    .await
}

struct ProxyArgs {
    state: AppState,
    actor: Actor,
    method: &'static str,
    id: String,
    path: String,
    query: HashMap<String, String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
}

async fn proxy_inner(args: ProxyArgs) -> Result<Response, ApiError> {
    let ProxyArgs {
        state,
        actor,
        method,
        id,
        path,
        query,
        headers,
        body,
    } = args;
    actor.require_board()?;
    let parsed_body = if method == "GET" || body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice::<Value>(&body).map_err(|_| {
            ApiError::validation("plugin api routes accept JSON request bodies only")
        })?
    };
    // Never forward caller credentials (`Authorization`, `Cookie`)
    // to the worker process; `call_api` strips again as defense in
    // depth for non-HTTP callers.
    let header_pairs: Vec<(String, String)> = headers
        .iter()
        .filter(|(name, _)| !is_credential_header(name.as_str()))
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_owned(), value.to_owned()))
        })
        .collect();
    let response = state
        .plugins
        .call_api(
            &id,
            PluginApiRequest {
                method: method.to_owned(),
                path,
                query: query.into_iter().collect(),
                body: parsed_body,
                headers: header_pairs,
            },
        )
        .await
        .map_err(plugin_error)?;
    let status = StatusCode::from_u16(response.status).unwrap_or(StatusCode::OK);
    let mut builder = Response::builder().status(status);
    for (name, value) in &response.headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::try_from(name.as_str()),
            HeaderValue::try_from(value.as_str()),
        ) {
            builder = builder.header(name, value);
        }
    }
    let body_bytes = if status == StatusCode::NO_CONTENT {
        Vec::new()
    } else {
        builder = builder.header(axum::http::header::CONTENT_TYPE, "application/json");
        serde_json::to_vec(&response.body).unwrap_or_default()
    };
    builder
        .body(Body::from(body_bytes))
        .map_err(|_| ApiError::internal("failed to build plugin response"))
}
