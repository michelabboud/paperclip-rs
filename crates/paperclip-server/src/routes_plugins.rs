//! Plugin host endpoints (Phase 4 contract section 7.1/7.4).
//!
//! `GET /api/plugins` discovers from the configured plugin dir
//! (empty when unset — nothing spawns), `PUT
//! /api/plugins/{id}/config` writes per-company plugin config
//! (Phase 7 S4), start/stop/restart drive
//! the worker lifecycle, and `/api/plugins/{id}/api/{*path}`
//! forwards to the running worker's `handleApiRequest` — only
//! when the manifest declared `apiRoutes` and the worker
//! advertised the method, never a host-synthesized response. All
//! handlers are board-gated via [`Actor::require_board`]; there is
//! no auth exemption for these paths.

use std::collections::HashMap;
use std::time::UNIX_EPOCH;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::{get, post, put};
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
        .route("/api/plugins/{id}/config", put(set_plugin_config))
        .route(
            "/api/plugins/{id}/api/{*path}",
            get(proxy_api_get).post(proxy_api_post),
        )
        .route(
            "/api/plugins/{id}/api",
            get(proxy_api_root_get).post(proxy_api_root_post),
        )
        .route("/_plugins/{id}/ui/{*path}", get(serve_plugin_ui))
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

/// `PUT /api/plugins/{id}/config` (Phase 7 S4, contract section
/// 7.2): board-gated per-company plugin config write. Body is
/// `{companyId, config}`; the manifest must be
/// discovered/registered (unknown plugin 404), the actor must
/// reach the company (`require_company`, cross-company 404),
/// and agents answer 403 via `require_board` first. The row is
/// read back by `config.get` only under a matching call
/// context — never by params.
async fn set_plugin_config(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    actor.require_board()?;
    let manifests = state.plugins.discover().await.map_err(plugin_error)?;
    if !manifests.iter().any(|manifest| manifest.id == id) {
        return Err(ApiError::not_found(format!("plugin {id} not found")));
    }
    if !body.is_object() {
        return Err(ApiError::validation("request body must be a JSON object"));
    }
    let company_id = body
        .get("companyId")
        .and_then(Value::as_str)
        .and_then(|text| text.parse::<uuid::Uuid>().ok())
        .ok_or_else(|| ApiError::validation("companyId must be a UUID"))?;
    let config = body
        .get("config")
        .cloned()
        .ok_or_else(|| ApiError::validation("config is required"))?;
    actor.require_company(company_id)?;
    state
        .plugins
        .host
        .set_plugin_config(&id, company_id, &config)
        .await
        .map_err(ApiError::internal)?;
    // Phase 8 section 6.2: after the row is persisted, notify
    // the company-bound incarnation (`configChanged`, with a
    // restart of that incarnation when the worker answers
    // `METHOD_NOT_IMPLEMENTED`). Delivery failure never undoes
    // the persisted write or fails this response; it is logged.
    if let Err(err) = state
        .plugins
        .notify_config_changed(&id, company_id, &config)
        .await
    {
        tracing::warn!(
            plugin = %id,
            company = %company_id,
            error = %err,
            "configChanged delivery failed after config persist"
        );
    }
    Ok(Json(json!({
        "pluginId": id,
        "companyId": company_id.to_string(),
        "config": config,
    })))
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
    // Host-sourced company scope for the worker params (Phase 7
    // S4 groundwork): a company-scoped board key supplies its
    // company; unscoped actors supply none. This never binds
    // the worker's later worker-to-host calls.
    let company_id = match &actor {
        Actor::Board { company_scope, .. } => *company_scope,
        _ => None,
    };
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
                company_id,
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

/// `GET /_plugins/{id}/ui/{*path}` (Phase 5 section 6C): serve a
/// declared plugin UI asset after per-request canonical containment
/// inside the canonical ui dir (symlinks included), so any escape
/// is refused and outside bytes are never served. Board-gated like
/// every sibling; no auth exemption.
async fn serve_plugin_ui(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, path)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    actor.require_board()?;
    let Some(ui_dir) = state.plugins.ui_dir(&id).await.map_err(plugin_error)? else {
        return Err(ApiError::not_found(format!(
            "plugin {id} has no UI entrypoint"
        )));
    };
    let canonical = match ui_dir.join(&path).canonicalize() {
        Ok(candidate) => candidate,
        Err(_) => {
            return Err(ApiError::not_found("plugin UI asset not found"));
        }
    };
    if !canonical.starts_with(&ui_dir) {
        return Err(ApiError::forbidden(
            "plugin UI path escapes the plugin ui directory",
        ));
    }
    if !canonical.is_file() {
        return Err(ApiError::not_found("plugin UI asset not found"));
    }
    let metadata = tokio::fs::metadata(&canonical)
        .await
        .map_err(|_| ApiError::internal("failed to stat plugin UI asset"))?;
    let mtime_secs = metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let etag = format!("\"{:x}-{:x}\"", metadata.len(), mtime_secs);
    if headers
        .get(axum::http::header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        == Some(etag.as_str())
    {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(axum::http::header::ETAG, etag)
            .body(Body::empty())
            .map_err(|_| ApiError::internal("failed to build plugin response"));
    }
    let bytes = tokio::fs::read(&canonical)
        .await
        .map_err(|_| ApiError::internal("failed to read plugin UI asset"))?;
    let extension = canonical
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    let content_type = match extension.as_deref() {
        Some("js" | "mjs") => "text/javascript",
        Some("css") => "text/css",
        Some("json" | "map") => "application/json",
        Some("html") => "text/html",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("woff2") => "font/woff2",
        Some("txt") => "text/plain",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, content_type)
        .header(axum::http::header::ETAG, etag)
        .body(Body::from(bytes))
        .map_err(|_| ApiError::internal("failed to build plugin response"))
}
