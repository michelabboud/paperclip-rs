//! Plugin host endpoints (Phase 4 contract section 7.1/7.4).
//!
//! `GET /api/plugins` discovers from the configured plugin dir
//! (empty when unset — nothing spawns), `PUT
//! /api/plugins/{id}/config` writes per-company plugin config
//! (Phase 7 S4), start/stop/restart drive
//! the worker lifecycle, and `/api/plugins/{id}/api/{*path}`
//! forwards to the running worker's `handleApiRequest` — only
//! when the manifest declared `apiRoutes` and the worker
//! advertised the method, never a host-synthesized response.
//! Discovery and UI assets require organization access. Instance
//! management requires instance administration. Company workers
//! use the actor's effective company access.

use std::collections::HashMap;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::plugin_worker::{PluginApiRequest, PluginError, is_credential_header};

pub fn routes() -> Router<AppState> {
    Router::new()
        // GET /api/plugins is DB-registry-backed in
        // routes_plugin_registry.rs (W3-36); disk discovery
        // here drives worker lifecycle only.
        .route("/api/plugins/{id}/start", post(start_plugin))
        .route("/api/plugins/{id}/stop", post(stop_plugin))
        .route("/api/plugins/{id}/restart", post(restart_plugin))
        .route(
            "/api/plugins/{id}/companies/{cid}/start",
            post(start_plugin_for_company),
        )
        .route(
            "/api/plugins/{id}/companies/{cid}/stop",
            post(stop_plugin_for_company),
        )
        .route(
            "/api/plugins/{id}/companies/{cid}/restart",
            post(restart_plugin_for_company),
        )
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

async fn lifecycle(
    state: &AppState,
    actor: &Actor,
    id: &str,
    action: &str,
) -> Result<Json<Value>, ApiError> {
    actor.require_instance_admin()?;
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

/// Per-company lifecycle (Phase 9 section 3.1): the ONLY HTTP
/// path that spawns or revives a company-bound incarnation.
/// Same gates as the config PUT (board +
/// `require_company`); malformed `cid` answers 404 like the
/// routines siblings, and an unknown plugin answers 404 via
/// `plugin_error`. Instance incarnation is untouched.
async fn lifecycle_for_company(
    state: &AppState,
    actor: &Actor,
    id: &str,
    cid: &str,
    action: &str,
) -> Result<Json<Value>, ApiError> {
    actor.require_board()?;
    let company_id =
        uuid::Uuid::parse_str(cid).map_err(|_| ApiError::not_found("resource not found"))?;
    actor.require_company(company_id)?;
    state.store.get_company(company_id).await?;
    let result = match action {
        "start" => state.plugins.start_for_company(id, company_id).await,
        "stop" => state.plugins.stop_for_company(id, company_id).await,
        _ => state.plugins.restart_for_company(id, company_id).await,
    };
    result.map_err(plugin_error)?;
    let worker_state = state.plugins.state_for_company(id, company_id).await;
    Ok(Json(json!({
        "id": id,
        "companyId": company_id.to_string(),
        "state": worker_state.map(|s| s.as_str()),
    })))
}

async fn start_plugin_for_company(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, cid)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    lifecycle_for_company(&state, &actor, &id, &cid, "start").await
}

async fn stop_plugin_for_company(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, cid)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    lifecycle_for_company(&state, &actor, &id, &cid, "stop").await
}

async fn restart_plugin_for_company(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, cid)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    lifecycle_for_company(&state, &actor, &id, &cid, "restart").await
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
    state.store.get_company(company_id).await?;
    let manifests = state.plugins.discover().await.map_err(plugin_error)?;
    let Some(manifest) = manifests.iter().find(|manifest| manifest.id == id) else {
        return Err(ApiError::not_found(format!("plugin {id} not found")));
    };
    let manifest = manifest.clone();
    // Phase 10 S5.2: extract secret bindings BEFORE persist and
    // validate every distinct secret against this company;
    // missing/cross-company refuses the whole PUT (config not
    // persisted, bindings unchanged). One atomic sync replaces
    // the plain upsert; the spawn/notify branch below is
    // unchanged.
    let bindings = crate::plugin_host::plugin_secrets::extract_secret_ref_bindings(
        &config,
        manifest.instance_config_schema.as_ref(),
    )
    .map_err(ApiError::validation)?;
    {
        let mut seen: Vec<uuid::Uuid> = Vec::new();
        for binding in &bindings {
            if seen.contains(&binding.secret_id) {
                continue;
            }
            seen.push(binding.secret_id);
            let owned = state
                .store
                .get_secret(binding.secret_id)
                .await
                .map_err(ApiError::from)?;
            if !owned.is_some_and(|row| row.company_id == company_id) {
                return Err(ApiError::validation(
                    "Plugin config references a secret outside the selected company",
                ));
            }
        }
    }
    let ref_values: Vec<Value> = bindings.iter().map(|binding| binding.to_value()).collect();
    state
        .plugins
        .host
        .sync_and_set_plugin_config(&id, company_id, &config, &ref_values)
        .await
        .map_err(ApiError::internal)?;
    // Phase 9 section 3.1: with the row persisted, a company
    // with NO incarnation record is newly configured — spawn
    // its bound incarnation now (it reads this row at
    // `initialize`). A present record (Running, Stopped, or
    // Crashed) takes the Phase 8 notify path only
    // (`configChanged`, with a restart of that incarnation
    // when the worker answers `METHOD_NOT_IMPLEMENTED`):
    // PUT never revives a crashed incarnation — the explicit
    // per-company restart route does. Spawn/delivery failure
    // never undoes the persisted write or fails this response;
    // it is logged.
    if state
        .plugins
        .state_for_company(&id, company_id)
        .await
        .is_none()
    {
        if let Err(err) = state.plugins.start_for_company(&id, company_id).await {
            tracing::warn!(
                plugin = %id,
                company = %company_id,
                error = %err,
                "config PUT spawn for newly configured company failed after config persist"
            );
        }
    } else if let Err(err) = state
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

/// Company workers have a fixed host scope. Resolve the request
/// selection before contacting a worker, including the instance fallback.
fn authorize_plugin_proxy(
    actor: &Actor,
    requested_company: Option<&str>,
) -> Result<Option<uuid::Uuid>, ApiError> {
    actor.require_board()?;
    let requested_company = requested_company
        .map(str::parse::<uuid::Uuid>)
        .transpose()
        .map_err(|_| ApiError::validation("companyId must be a UUID"))?;
    let company_scope = match actor {
        Actor::Board { company_scope, .. } => *company_scope,
        _ => None,
    };
    let company_id = requested_company.or(company_scope);
    if let Some(company_id) = company_id {
        actor.require_company(company_id)?;
    } else {
        actor.require_instance_admin()?;
    }
    Ok(company_id)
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
    let company_id = authorize_plugin_proxy(&actor, query.get("companyId").map(String::as_str))?;
    if let Some(company_id) = company_id {
        state.store.get_company(company_id).await?;
    }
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

/// Serve a declared UI asset within the canonical UI directory.
fn ui_error(status: StatusCode, message: &str) -> Response {
    (status, axum::Json(serde_json::json!({ "error": message }))).into_response()
}

fn is_uuid_input(raw: &str) -> bool {
    let hex: String = raw.chars().filter(|ch| *ch != '-').collect();
    // TS UUID_INPUT_PATTERN allows dashes only in canonical spots;
    // the 32-hex check after dash-stripping is the observable core.
    raw.len() <= 36 && hex.len() == 32 && hex.chars().all(|ch| ch.is_ascii_hexdigit())
}

/// Lexical `path.resolve` normalization (no filesystem access).
fn clean_path(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_plugin_ui_dir(
    local_plugin_dir: Option<&std::path::Path>,
    package_name: &str,
    entrypoints_ui: &str,
    package_path: Option<&str>,
) -> Option<std::path::PathBuf> {
    if let Some(package_path) = package_path.filter(|value| !value.is_empty()) {
        let resolved_package = clean_path(std::path::Path::new(package_path));
        if resolved_package.exists() {
            let candidate = clean_path(&resolved_package.join(entrypoints_ui));
            // TS string-prefix containment (preserved verbatim).
            if candidate
                .to_string_lossy()
                .starts_with(&resolved_package.to_string_lossy().into_owned())
                && candidate.exists()
            {
                return Some(candidate);
            }
        }
    }
    let local_plugin_dir = local_plugin_dir?;
    let mut package_root = local_plugin_dir.join("node_modules");
    for segment in package_name.split('/') {
        package_root.push(segment);
    }
    if !package_root.exists() {
        let direct = local_plugin_dir.join(package_name);
        if direct.exists() {
            package_root = direct;
        } else {
            return None;
        }
    }
    let ui_dir = clean_path(&package_root.join(entrypoints_ui));
    if ui_dir.exists() { Some(ui_dir) } else { None }
}

fn is_content_hashed(basename: &str) -> bool {
    let Some((stem, _ext)) = basename.rsplit_once('.') else {
        return false;
    };
    let bytes = stem.as_bytes();
    for i in (0..bytes.len()).rev() {
        if bytes[i] == b'-' || bytes[i] == b'.' {
            let tail = &stem[i + 1..];
            return tail.len() >= 8 && tail.chars().all(|ch| ch.is_ascii_hexdigit());
        }
    }
    false
}

fn ui_mime(path: &std::path::Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "html" => "text/html; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "eot" => "application/vnd.ms-fontobject",
        "ico" => "image/x-icon",
        "txt" => "text/plain; charset=utf-8",
        _ => return None,
    })
}

/// Compact MD5 (RFC 1321) for the TS ETag format
/// `"` + md5(`v2:{size}-{mtimeMs}`)[0:16] + `"`.
fn md5_hex(input: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];
    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut data = input.to_vec();
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_le_bytes());
    for chunk in data.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let tmp = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(tmp.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = String::with_capacity(32);
    for word in [a0, b0, c0, d0] {
        for byte in word.to_le_bytes() {
            out.push_str(&format!("{byte:02x}"));
        }
    }
    out
}

/// DB-backed plugin UI serving (W3-36; TS plugin-ui-static.ts).
/// No upfront auth: `?companyId` is the only access trigger and
/// absent means public (ready plugins only). `devUiUrl` proxy is
/// deferred (falls through to static, as when unconfigured).
async fn serve_plugin_ui(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, path)): Path<(String, String)>,
    Query(query): Query<Vec<(String, String)>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    // Authenticated deployments keep the pre-W3-36 posture
    // (anon 401); local mode serves ready plugins publicly
    // without companyId, per TS plugin-ui-static.
    if matches!(actor, Actor::None)
        && state.config.deployment_mode == crate::config::DeploymentMode::Authenticated
    {
        return Ok(ui_error(
            StatusCode::UNAUTHORIZED,
            "authentication required",
        ));
    }
    if path.is_empty() {
        return Ok(ui_error(StatusCode::BAD_REQUEST, "File path is required"));
    }
    let stripped = id
        .strip_prefix('{')
        .and_then(|value| value.strip_suffix('}'))
        .unwrap_or(&id)
        .to_owned();
    let plugin = if is_uuid_input(&stripped) {
        match uuid::Uuid::parse_str(&stripped) {
            Ok(uuid) => state.store.get_plugin_by_id(uuid).await?,
            Err(_) => None,
        }
    } else {
        None
    }
    .or(state.store.get_plugin_by_key(&id).await?);
    let Some(plugin) = plugin else {
        return Ok(ui_error(StatusCode::NOT_FOUND, "Plugin not found"));
    };
    if plugin.status != "ready" {
        return Ok(ui_error(
            StatusCode::FORBIDDEN,
            &format!("Plugin UI is not available (status: {})", plugin.status),
        ));
    }
    let manifest: Value = serde_json::from_str(&plugin.manifest_json).unwrap_or(Value::Null);
    let entrypoints_ui = manifest
        .get("entrypoints")
        .and_then(|entrypoints| entrypoints.get("ui"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let Some(entrypoints_ui) = entrypoints_ui else {
        return Ok(ui_error(
            StatusCode::NOT_FOUND,
            "Plugin does not declare a UI bundle",
        ));
    };
    let company_values: Vec<&String> = query
        .iter()
        .filter(|(key, _)| key == "companyId")
        .map(|(_, value)| value)
        .collect();
    if company_values.len() > 1 {
        return Ok(ui_error(
            StatusCode::BAD_REQUEST,
            "\"companyId\" must be a string when provided",
        ));
    }
    if let Some(raw_company) = company_values.first() {
        let company_id = raw_company.trim();
        if !company_id.is_empty() {
            let parsed = uuid::Uuid::parse_str(company_id).ok();
            match &actor {
                Actor::None => {
                    return Ok(ui_error(StatusCode::UNAUTHORIZED, "Unauthorized"));
                }
                Actor::Agent {
                    company_id: owner, ..
                } => {
                    if parsed != Some(*owner) {
                        return Ok(ui_error(
                            StatusCode::FORBIDDEN,
                            "Agent key cannot access another company",
                        ));
                    }
                }
                Actor::Board { .. } => {
                    let allowed = parsed.is_some_and(|cid| actor.can_access_company(cid));
                    if !allowed {
                        return Ok(ui_error(
                            StatusCode::FORBIDDEN,
                            "User does not have access to this company",
                        ));
                    }
                }
            }
        }
    }
    let Some(ui_dir) = resolve_plugin_ui_dir(
        state.config.plugin_dir.as_deref(),
        &plugin.package_name,
        entrypoints_ui,
        plugin.package_path.as_deref(),
    ) else {
        return Ok(ui_error(
            StatusCode::NOT_FOUND,
            "Plugin UI directory not found",
        ));
    };
    let requested = if std::path::Path::new(&path).is_absolute() {
        clean_path(std::path::Path::new(&path))
    } else {
        clean_path(&ui_dir.join(&path))
    };
    let Ok(real_file) = requested.canonicalize() else {
        return Ok(ui_error(StatusCode::NOT_FOUND, "File not found"));
    };
    let Ok(real_ui_dir) = ui_dir.canonicalize() else {
        return Ok(ui_error(StatusCode::NOT_FOUND, "File not found"));
    };
    if real_file.strip_prefix(&real_ui_dir).is_err() {
        return Ok(ui_error(StatusCode::FORBIDDEN, "Access denied"));
    }
    if !real_file.is_file() {
        return Ok(ui_error(StatusCode::NOT_FOUND, "File not found"));
    }
    let metadata = tokio::fs::metadata(&real_file)
        .await
        .map_err(|_| ApiError::internal("Failed to serve file"))?;
    let basename = real_file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut builder = Response::builder();
    builder = builder.header(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN, "*");
    if is_content_hashed(&basename) {
        builder = builder.header(
            axum::http::header::CACHE_CONTROL,
            "public, max-age=31536000, immutable",
        );
    } else {
        let mtime_ms = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let digest = md5_hex(format!("v2:{}-{mtime_ms}", metadata.len()).as_bytes());
        let etag = format!("\"{}\"", &digest[..16]);
        if headers
            .get(axum::http::header::IF_NONE_MATCH)
            .and_then(|value| value.to_str().ok())
            == Some(etag.as_str())
        {
            let not_modified = builder
                .status(StatusCode::NOT_MODIFIED)
                .header(
                    axum::http::header::CACHE_CONTROL,
                    "public, max-age=0, must-revalidate",
                )
                .header(axum::http::header::ETAG, etag)
                .body(Body::empty())
                .map_err(|_| ApiError::internal("Failed to serve file"))?;
            return Ok(not_modified);
        }
        builder = builder
            .header(
                axum::http::header::CACHE_CONTROL,
                "public, max-age=0, must-revalidate",
            )
            .header(axum::http::header::ETAG, etag);
    }
    if let Some(content_type) = ui_mime(&real_file) {
        builder = builder.header(axum::http::header::CONTENT_TYPE, content_type);
    }
    let bytes = tokio::fs::read(&real_file)
        .await
        .map_err(|_| ApiError::internal("Failed to serve file"))?;
    builder
        .status(StatusCode::OK)
        .body(Body::from(bytes))
        .map_err(|_| ApiError::internal("Failed to serve file"))
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, SocketAddr};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use paperclip_db::Store;
    use tower::ServiceExt as _;

    use crate::plugin_host::PluginHost;
    use crate::plugin_worker::{PluginManager, SupervisorConfig, WorkerState};

    /// Minimal fake NDJSON worker: answers `initialize` storing
    /// its params, echoes them (plus any `configChanged`) on
    /// `handleApiRequest`. Mode `crash-always` exits at startup.
    const FAKE_WORKER: &str = r#"#!/usr/bin/env python3
import json, sys
MODE = "__MODE__"
if MODE == "crash-always":
    sys.exit(3)
init = {}
config_changed = None
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    if "method" not in msg:
        continue
    m = msg.get("method")
    mid = msg.get("id")
    if m == "initialize":
        init = msg.get("params", {}) or {}
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"ok": True, "supportedMethods": ["initialize", "health", "shutdown", "configChanged", "handleApiRequest"]}}), flush=True)
    elif m == "configChanged":
        config_changed = msg.get("params")
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}}), flush=True)
    elif m == "handleApiRequest":
        body = {"params": msg.get("params"), "initCompanyId": init.get("companyId"), "initConfig": init.get("config"), "configChanged": config_changed}
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"status": 200, "headers": {}, "body": body}}), flush=True)
    elif m == "shutdown":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}}), flush=True)
        break
    elif m == "health":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}}), flush=True)
    else:
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "error": {"code": -32004, "message": "no such method"}}), flush=True)
"#;

    fn test_cfg() -> SupervisorConfig {
        SupervisorConfig {
            backoff_base: Duration::from_millis(20),
            backoff_cap: Duration::from_millis(100),
            max_restarts: 2,
            restart_window: Duration::from_secs(60),
            initialize_timeout: Duration::from_secs(3),
            shutdown_drain: Duration::from_millis(200),
            term_grace: Duration::from_millis(200),
            call_timeout: Duration::from_secs(3),
        }
    }

    fn write_plugin(parent: &Path, dir_name: &str, id: &str, mode: &str) -> PathBuf {
        let root = parent.join(dir_name);
        std::fs::create_dir_all(&root).expect("plugin root");
        let script = root.join("worker.py");
        std::fs::write(&script, FAKE_WORKER.replace("__MODE__", mode)).expect("worker script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod worker");
        let manifest = json!({
            "id": id,
            "apiVersion": 1,
            "capabilities": [],
            "entrypoints": { "worker": "worker.py" },
            "apiRoutes": true,
        });
        std::fs::write(
            root.join("manifest.json"),
            serde_json::to_string(&manifest).expect("manifest json"),
        )
        .expect("manifest file");
        root
    }

    async fn send(router: axum::Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    fn peered(req: Request<Body>) -> Request<Body> {
        let mut req = req;
        req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
            IpAddr::from([127, 0, 0, 1]),
            49152,
        )));
        req
    }

    fn post_req(peer: bool, uri: String) -> Request<Body> {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request");
        if peer { peered(req) } else { req }
    }

    /// AppState over a memory store with a fast-test plugin
    /// manager rooted at `dir` (the `plugins` field is pub).
    async fn test_state(dir: &Path) -> (AppState, Store) {
        let store = Store::connect_memory().await.expect("memory store");
        let dir_string = dir.to_string_lossy().into_owned();
        let config = crate::config::Config::from_getter(move |key| {
            (key == "PAPERCLIP_PLUGIN_DIR").then(|| dir_string.clone())
        })
        .expect("local config");
        let mut state = AppState::new(store.clone(), config);
        state.plugins = std::sync::Arc::new(PluginManager::with_config(
            Some(dir.to_path_buf()),
            test_cfg(),
            std::sync::Arc::new(PluginHost::with_store(json!({}), Some(store.clone()))),
        ));
        (state, store)
    }

    fn echo_request(company_id: Option<uuid::Uuid>) -> PluginApiRequest {
        PluginApiRequest {
            method: "GET".to_owned(),
            path: "echo".to_owned(),
            query: Vec::new(),
            body: json!({}),
            headers: Vec::new(),
            company_id,
        }
    }

    async fn wait_for_company_state(
        state: &AppState,
        id: &str,
        company: uuid::Uuid,
        want: WorkerState,
    ) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if state.plugins.state_for_company(id, company).await == Some(want) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "incarnation {id}@{company} did not reach {want:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn temp_plugins_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "paperclip-route-plugin-test-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("temp plugin dir");
        dir
    }

    #[test]
    fn plugin_scope_requires_the_matching_company_or_instance_authority() {
        let company_id = uuid::Uuid::new_v4();
        let selected = company_id.to_string();
        let member = Actor::Board {
            user_id: uuid::Uuid::new_v4(),
            source: crate::auth::BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![company_id],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        };
        assert!(member.require_board_org_access().is_ok());
        assert_eq!(
            authorize_plugin_proxy(&member, None).unwrap_err().status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            authorize_plugin_proxy(&member, Some(&selected)).unwrap(),
            Some(company_id)
        );

        let mut viewer = member.clone();
        if let Actor::Board {
            read_only_companies,
            ..
        } = &mut viewer
        {
            read_only_companies.push(company_id);
        }
        assert_eq!(
            authorize_plugin_proxy(&viewer, Some(&selected))
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );

        let mut scoped = member.clone();
        if let Actor::Board { company_scope, .. } = &mut scoped {
            *company_scope = Some(company_id);
        }
        assert_eq!(
            authorize_plugin_proxy(&scoped, None).unwrap(),
            Some(company_id)
        );

        let mut admin = member;
        if let Actor::Board { memberships, .. } = &mut admin {
            memberships.clear();
        }
        assert!(admin.require_board_org_access().is_err());
        if let Actor::Board { instance_admin, .. } = &mut admin {
            *instance_admin = true;
        }
        assert_eq!(authorize_plugin_proxy(&admin, None).unwrap(), None);
    }

    /// Phase 9 section 3.1 (public path): the per-company HTTP
    /// routes spawn/stop/restart ONLY that company's bound
    /// incarnation; unknown plugin and malformed company answer
    /// 404; unauthenticated answers 401.
    #[tokio::test]
    async fn company_lifecycle_routes_spawn_bound_incarnation() {
        let dir = temp_plugins_dir("lifecycle");
        write_plugin(&dir, "good", "acme.good", "normal");
        let (state, store) = test_state(&dir).await;
        let company_a = store
            .create_company("A Co", "ACA")
            .await
            .expect("company A");
        let company_b = store
            .create_company("B Co", "BCB")
            .await
            .expect("company B");
        let router = routes().with_state(state.clone());
        let base_a = format!("/api/plugins/acme.good/companies/{}/start", company_a.id);

        // Unauthenticated (no peer): 401 before anything spawns.
        let (status, _) = send(router.clone(), post_req(false, base_a.clone())).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            state
                .plugins
                .state_for_company("acme.good", company_a.id)
                .await,
            None
        );

        // Malformed company id: 404.
        let (status, _) = send(
            router.clone(),
            post_req(
                true,
                "/api/plugins/acme.good/companies/nope/start".to_owned(),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Unknown plugin: 404 via plugin_error.
        let (status, _) = send(
            router.clone(),
            post_req(
                true,
                format!("/api/plugins/acme.unknown/companies/{}/start", company_a.id),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Public start spawns the bound incarnation only.
        let (status, body) = send(router.clone(), post_req(true, base_a)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["companyId"], json!(company_a.id.to_string()));
        assert_eq!(body["state"], json!("running"));
        assert_eq!(
            state
                .plugins
                .state_for_company("acme.good", company_a.id)
                .await,
            Some(WorkerState::Running)
        );
        assert_eq!(
            state
                .plugins
                .state_for_company("acme.good", company_b.id)
                .await,
            None
        );
        assert_eq!(state.plugins.state("acme.good").await, None);
        let resp = state
            .plugins
            .call_api("acme.good", echo_request(Some(company_a.id)))
            .await
            .expect("bound incarnation serves");
        assert_eq!(
            resp.body["initCompanyId"],
            json!(company_a.id.to_string()),
            "spawned via HTTP route must be bound to company A: {resp:?}"
        );

        // Start sibling B, then restart A via HTTP: B untouched.
        let (status, _) = send(
            router.clone(),
            post_req(
                true,
                format!("/api/plugins/acme.good/companies/{}/start", company_b.id),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = send(
            router.clone(),
            post_req(
                true,
                format!("/api/plugins/acme.good/companies/{}/restart", company_a.id),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["state"], json!("running"));
        assert_eq!(
            state
                .plugins
                .state_for_company("acme.good", company_b.id)
                .await,
            Some(WorkerState::Running)
        );

        // Stop A via HTTP: B keeps running.
        let (status, body) = send(
            router.clone(),
            post_req(
                true,
                format!("/api/plugins/acme.good/companies/{}/stop", company_a.id),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["state"], json!("stopped"));
        assert_eq!(
            state
                .plugins
                .state_for_company("acme.good", company_b.id)
                .await,
            Some(WorkerState::Running)
        );

        state
            .plugins
            .stop_for_company("acme.good", company_b.id)
            .await
            .expect("stop B cleanup");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Phase 9 section 3.1 (public path): a config PUT for a
    /// company with no incarnation record spawns it bound to
    /// that company reading the just-persisted row; a second PUT
    /// (record present, Running) notifies only; after an HTTP
    /// stop (record present, Stopped) PUT no longer spawns.
    #[tokio::test]
    async fn config_put_spawns_absent_record_only() {
        let dir = temp_plugins_dir("config-put");
        write_plugin(&dir, "good", "acme.good", "normal");
        let (state, store) = test_state(&dir).await;
        let company_a = store
            .create_company("A Co", "ACA")
            .await
            .expect("company A");
        let router = routes().with_state(state.clone());
        let put = |config: Value| {
            peered(
                Request::builder()
                    .method("PUT")
                    .uri("/api/plugins/acme.good/config")
                    .header("host", "localhost")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "companyId": company_a.id.to_string(), "config": config })
                            .to_string(),
                    ))
                    .expect("request"),
            )
        };

        let (status, _) = send(router.clone(), put(json!({ "theme": "a" }))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            state
                .plugins
                .state_for_company("acme.good", company_a.id)
                .await,
            Some(WorkerState::Running),
            "PUT on absent record must spawn"
        );
        let resp = state
            .plugins
            .call_api("acme.good", echo_request(Some(company_a.id)))
            .await
            .expect("call A");
        assert_eq!(resp.body["initConfig"], json!({ "theme": "a" }));
        assert_eq!(resp.body["initCompanyId"], json!(company_a.id.to_string()));
        let (status, proxied) = send(
            router.clone(),
            peered(
                Request::builder()
                    .uri(format!(
                        "/api/plugins/acme.good/api/echo?companyId={}",
                        company_a.id
                    ))
                    .header("host", "localhost")
                    .body(Body::empty())
                    .unwrap(),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{proxied}");
        assert_eq!(proxied["initCompanyId"], json!(company_a.id));

        // Record present + Running: notify path delivers
        // configChanged to the same incarnation.
        let (status, _) = send(router.clone(), put(json!({ "theme": "b" }))).await;
        assert_eq!(status, StatusCode::OK);
        let resp = state
            .plugins
            .call_api("acme.good", echo_request(Some(company_a.id)))
            .await
            .expect("call A after second PUT");
        assert_eq!(
            resp.body["configChanged"]["config"],
            json!({ "theme": "b" })
        );

        // Record present + Stopped (via the public stop route):
        // PUT must not respawn.
        let (status, _) = send(
            router.clone(),
            post_req(
                true,
                format!("/api/plugins/acme.good/companies/{}/stop", company_a.id),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send(router, put(json!({ "theme": "c" }))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            state
                .plugins
                .state_for_company("acme.good", company_a.id)
                .await,
            Some(WorkerState::Stopped),
            "PUT on present record must not spawn"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Phase 9 section 3.1 crash guard (public path): a config
    /// PUT against a present-but-Crashed record notifies only —
    /// revival stays with the explicit restart route.
    #[tokio::test]
    async fn config_put_does_not_revive_crashed_incarnation() {
        let dir = temp_plugins_dir("config-put-crashed");
        write_plugin(&dir, "bad", "acme.bad", "crash-always");
        let (state, store) = test_state(&dir).await;
        let company_a = store
            .create_company("A Co", "ACA")
            .await
            .expect("company A");
        // Drive the bound incarnation to Crashed (result ignored:
        // the crash-always handshake may fail fast).
        let _ = state
            .plugins
            .start_for_company("acme.bad", company_a.id)
            .await;
        wait_for_company_state(&state, "acme.bad", company_a.id, WorkerState::Crashed).await;

        let router = routes().with_state(state.clone());
        let (status, _) = send(
            router,
            peered(
                Request::builder()
                    .method("PUT")
                    .uri("/api/plugins/acme.bad/config")
                    .header("host", "localhost")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "companyId": company_a.id.to_string(),
                            "config": { "theme": "revive-me-not" }
                        })
                        .to_string(),
                    ))
                    .expect("request"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // Give any (buggy) auto-start a window to appear, then
        // require the record is still Crashed, never Running.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            state
                .plugins
                .state_for_company("acme.bad", company_a.id)
                .await,
            Some(WorkerState::Crashed),
            "PUT must not auto-start a crashed incarnation"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Phase 9 section 3.1: `call_api` never auto-starts — the
    /// public proxy answers 404 and no incarnation record
    /// appears.
    #[tokio::test]
    async fn proxy_never_auto_starts_incarnation() {
        let dir = temp_plugins_dir("proxy-no-spawn");
        write_plugin(&dir, "good", "acme.good", "normal");
        let (state, store) = test_state(&dir).await;
        let company_a = store
            .create_company("A Co", "ACA")
            .await
            .expect("company A");
        let router = routes().with_state(state.clone());
        let (status, _) = send(
            router,
            peered(
                Request::builder()
                    .method("GET")
                    .uri("/api/plugins/acme.good/api/echo")
                    .header("host", "localhost")
                    .body(Body::empty())
                    .expect("request"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(state.plugins.state("acme.good").await, None);
        assert_eq!(
            state
                .plugins
                .state_for_company("acme.good", company_a.id)
                .await,
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Phase 10 S5.2 PUT integration: secret_ref extraction +
    /// company validation before persist, atomic binding sync,
    /// stale-drop on re-PUT, and S5.3 declared tools/jobs on the
    /// list route. Fake worker never needs to run: PUT spawn
    /// failure for a newly configured company is logged, not
    /// fatal (Phase 9 branch), and assertions read the store.
    #[tokio::test]
    async fn config_put_syncs_secret_bindings_atomically() {
        let dir = temp_plugins_dir("secrets-put");
        // Plugin dir with schema-declared secret path + declared
        // tools/jobs (manifest widening S5.2/S5.3). Reuse the fake
        // worker script body via write_plugin, then rewrite the
        // manifest with the extra fields.
        let root = write_plugin(&dir, "good", "acme.good", "normal");
        let manifest = json!({
            "id": "acme.good",
            "apiVersion": 1,
            "capabilities": ["secrets.read-ref"],
            "entrypoints": { "worker": "worker.py" },
            "apiRoutes": true,
            "instanceConfigSchema": {
                "properties": { "apiKey": { "format": "secret-ref" } }
            },
            "tools": [{ "name": "echo.tool" }, { "noName": true }],
            "jobs": [{ "jobKey": "nightly.job" }],
        });
        std::fs::write(
            root.join("manifest.json"),
            serde_json::to_string(&manifest).expect("manifest json"),
        )
        .expect("manifest rewrite");

        let (state, store) = test_state(&dir).await;
        let company = store
            .create_company("Sec Co", "SCC")
            .await
            .expect("company");
        let other = store
            .create_company("Other Co", "OCC")
            .await
            .expect("other company");
        let secret_id = store
            .create_secret(company.id, "api-key", "company", "cipher", Some("user-1"))
            .await
            .expect("secret");
        let foreign_secret = store
            .create_secret(other.id, "api-key", "company", "cipher", Some("user-1"))
            .await
            .expect("foreign secret");
        let router = routes().with_state(state.clone());
        let put_config = |config: Value| {
            peered(
                Request::builder()
                    .method("PUT")
                    .uri("/api/plugins/acme.good/config")
                    .header("host", "localhost")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "companyId": company.id.to_string(), "config": config })
                            .to_string(),
                    ))
                    .expect("request"),
            )
        };
        let ref_of =
            |secret: uuid::Uuid| json!({ "type": "secret_ref", "secretId": secret.to_string() });

        // Same-company ref: persists + syncs one binding.
        let (status, body) = send(
            router.clone(),
            put_config(json!({ "apiKey": ref_of(secret_id) })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let bindings = store
            .list_plugin_secret_bindings(company.id, "acme.good", secret_id, None)
            .await
            .expect("bindings");
        assert_eq!(bindings.len(), 1, "{bindings:?}");
        assert_eq!(bindings[0]["configPath"], json!("apiKey"), "{bindings:?}");

        // Cross-company ref: 422 pinned message, config and
        // bindings unchanged.
        let (status, body) = send(
            router.clone(),
            put_config(json!({ "apiKey": ref_of(foreign_secret) })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|m| m
                    .contains("Plugin config references a secret outside the selected company")),
            "{body}"
        );
        let persisted = store
            .get_plugin_config("acme.good", company.id)
            .await
            .expect("config row")
            .expect("config persisted");
        assert_eq!(
            persisted["apiKey"]["secretId"],
            json!(secret_id.to_string())
        );
        let bindings = store
            .list_plugin_secret_bindings(company.id, "acme.good", secret_id, None)
            .await
            .expect("bindings unchanged");
        assert_eq!(bindings.len(), 1, "{bindings:?}");

        // Legacy bare UUID at the schema path → 422, no persist.
        let (status, body) = send(
            router.clone(),
            put_config(json!({ "apiKey": secret_id.to_string() })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        // Nested malformed secret_ref → 422.
        let (status, body) = send(
            router.clone(),
            put_config(json!({
                "deep": { "bad": { "type": "secret_ref", "secretId": "x" } }
            })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        // Re-PUT without refs: replaceAll drops the stale binding.
        let (status, body) = send(router.clone(), put_config(json!({ "theme": "dark" }))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let bindings = store
            .list_plugin_secret_bindings(company.id, "acme.good", secret_id, None)
            .await
            .expect("bindings dropped");
        assert!(bindings.is_empty(), "{bindings:?}");

        // List route is registry-backed (W3-36): the declared
        // tools/jobs travel inside manifestJson now.
        store
            .install_plugin(&paperclip_db::NewPlugin {
                plugin_key: "acme.good".to_owned(),
                package_name: "acme.good".to_owned(),
                version: "1.0.0".to_owned(),
                api_version: 1,
                categories_json: "[]".to_owned(),
                manifest_json: manifest.to_string(),
                package_path: None,
            })
            .await
            .expect("seed registry row");
        let list_router = routes()
            .merge(crate::routes_plugin_registry::routes())
            .with_state(state.clone());
        let (status, body) = send(
            list_router,
            peered(
                Request::builder()
                    .method("GET")
                    .uri("/api/plugins")
                    .header("host", "localhost")
                    .body(Body::empty())
                    .expect("request"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let entry = body
            .as_array()
            .expect("plugins array")
            .iter()
            .find(|entry| entry["pluginKey"] == json!("acme.good"))
            .expect("acme.good entry");
        assert_eq!(
            entry["manifestJson"]["tools"][0]["name"],
            json!("echo.tool"),
            "{entry}"
        );
        assert_eq!(
            entry["manifestJson"]["jobs"][0]["jobKey"],
            json!("nightly.job"),
            "{entry}"
        );

        // Stop any spawned incarnation so temp cleanup is quiet.
        let _ = state
            .plugins
            .stop_for_company("acme.good", company.id)
            .await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn md5_known_answer_vectors() {
        // RFC 1321 test suite (W3-36 ETag digest).
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"The quick brown fox jumps over the lazy dog"),
            "9e107d9d372bb6826bd81d3542a419d6"
        );
    }
}
