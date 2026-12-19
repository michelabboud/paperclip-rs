//! Plugin registry routes (W3-36): DB-backed list/get/health/
//! examples/ui-contributions reads and install/delete/enable/
//! disable/upgrade writes over migration 0082.
//!
//! LOUD DEFERRAL: loader execution (npm/local fetch + manifest
//! validation, worker activation, bundled auto-provision,
//! capability-escalation approval, `devUiUrl` proxy) is NOT
//! wired. Install validates fully (gates, manual 400s, cloud
//! floors) then defers loudly without inserting. Lifecycle ops
//! are DB-status-only — mirroring TS prod wiring, where the
//! route lifecycle is constructed without a loader. The disk
//! worker routes in `routes_plugins.rs` (start/stop/restart/
//! config/api-proxy) are unchanged W3-37 territory.
//!
//! Recorded divergences: anon reads answer house 401
//! `authentication required` (TS assertBoard would 403); the
//! disk-shape `GET /api/plugins` list is replaced by the TS DB
//! registry list; POST /upgrade performs no version fetch;
//! `supportsConfigTest` derives from disk discovery capabilities.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use paperclip_db::PluginRow;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;

/// Gate early-return: gates answer raw `Response` envelopes
/// (TS `code`/`remediation` fields ApiError cannot carry).
macro_rules! gate {
    ($gate:expr) => {
        if let Err(resp) = $gate {
            return Ok(resp);
        }
    };
}

pub const PLUGIN_STATUSES: [&str; 6] = [
    "installed",
    "ready",
    "disabled",
    "error",
    "upgrade_pending",
    "uninstalled",
];

const PLUGIN_ADMINISTRATION_SCOPE: &str = "Plugin management is board-only throughout: listing, installing, configuring (including choosing a secret for a plugin setting), enabling, disabling, upgrading and removing plugins have no agent route either.";

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/plugins", get(list_plugins))
        .route("/api/plugins/examples", get(list_examples))
        .route("/api/plugins/ui-contributions", get(list_ui_contributions))
        .route("/api/plugins/install", post(install_plugin_route))
        .route(
            "/api/plugins/{plugin_id}",
            get(get_plugin).delete(delete_plugin),
        )
        .route("/api/plugins/{plugin_id}/health", get(get_plugin_health))
        .route("/api/plugins/{plugin_id}/enable", post(enable_plugin))
        .route("/api/plugins/{plugin_id}/disable", post(disable_plugin))
        .route("/api/plugins/{plugin_id}/upgrade", post(upgrade_plugin))
        .route(
            "/api/plugins/{plugin_id}/config",
            get(get_plugin_config).post(save_plugin_config),
        )
        .route(
            "/api/plugins/{plugin_id}/config/test",
            post(test_plugin_config),
        )
        .route("/api/plugins/{plugin_id}/bridge/data", post(bridge_data))
        .route(
            "/api/plugins/{plugin_id}/bridge/action",
            post(bridge_action),
        )
        .route(
            "/api/plugins/{plugin_id}/data/{key}",
            post(bridge_data_keyed),
        )
        .route(
            "/api/plugins/{plugin_id}/actions/{key}",
            post(bridge_action_keyed),
        )
        .route(
            "/api/plugins/{plugin_id}/bridge/stream/{channel}",
            get(bridge_stream),
        )
        .route("/api/plugins/{plugin_id}/logs", get(list_plugin_logs_route))
        .route(
            "/api/plugins/{plugin_id}/jobs/{job_id}/runs",
            get(list_job_runs_route),
        )
        .route(
            "/api/plugins/{plugin_id}/jobs/{job_id}/trigger",
            post(trigger_job_route),
        )
        .route(
            "/api/plugins/{plugin_id}/webhooks/{endpoint_key}",
            post(webhook_route),
        )
        .route("/api/plugins/{plugin_id}/dashboard", get(dashboard_route))
}

// -- gates (TS authz.ts shapes) ------------------------------------------------

fn plugins_hidden(state: &AppState) -> bool {
    state
        .config
        .general_hidden_fields
        .contains("instance.plugins")
}

fn denied_api_path(uri: &Uri) -> String {
    let path = uri.path();
    path.strip_prefix("/api").unwrap_or(path).to_owned()
}

fn plugin_control_page(state: &AppState, path: &str) -> Option<(&'static str, String)> {
    if plugins_hidden(state) {
        return None;
    }
    let mut segments = path.split('/').filter(|s| !s.is_empty());
    if segments.next() != Some("plugins") {
        return None;
    }
    let segment = segments.next();
    const MANAGER_SEGMENTS: [&str; 4] = ["examples", "install", "tools", "ui-contributions"];
    let plugin_ref = segment.filter(|segment| {
        !MANAGER_SEGMENTS.contains(segment)
            && !segment.is_empty()
            && segment
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
            && segment
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphanumeric())
    });
    match plugin_ref {
        Some(plugin) => Some((
            "the plugin's settings",
            format!("/<prefix>/company/settings/instance/plugins/{plugin}"),
        )),
        None => Some((
            "plugin settings",
            "/<prefix>/company/settings/instance/plugins".to_owned(),
        )),
    }
}

fn board_access_required(state: &AppState, uri: &Uri) -> Response {
    let path = denied_api_path(uri);
    let scope = if path == "/plugins" || path.starts_with("/plugins/") {
        format!("{PLUGIN_ADMINISTRATION_SCOPE} ")
    } else {
        String::new()
    };
    let where_clause = match plugin_control_page(state, &path) {
        Some((page, href)) => format!(
            "They can do it in the Paperclip web app: link [Open {page}]({href}), with this conversation's company prefix as <prefix>."
        ),
        None => "They can do it in the Paperclip web app or with their own board credentials. Link a page only if you already know its route; do not search for one.".to_owned(),
    };
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": "Board access required",
            "code": "board_access_required",
            "remediation": format!(
                "This action is board-only by design and this denial is final: no agent credential, tool or other API route can do it, so do not search for one. Stop working on this step and reply now: tell the person that a board user must do it. {scope}{where_clause}"
            ),
        })),
    )
        .into_response()
}

/// TS `assertBoardOrgAccess` (reads). Anon keeps the house 401.
fn board_org_gate(state: &AppState, actor: &Actor, uri: &Uri) -> Result<(), Response> {
    match actor {
        Actor::None => Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "authentication required" })),
        )
            .into_response()),
        Actor::Agent { .. } => Err(board_access_required(state, uri)),
        Actor::Board {
            source,
            instance_admin,
            memberships,
            ..
        } => {
            if *source == BoardSource::LocalImplicit || *instance_admin || !memberships.is_empty() {
                Ok(())
            } else {
                Err((
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "error": "Company membership or instance admin access required"
                    })),
                )
                    .into_response())
            }
        }
    }
}

/// TS `assertInstanceAdmin` + `assertPluginManagementVisible`
/// (writes, in that order).
fn write_gate(state: &AppState, actor: &Actor, uri: &Uri) -> Result<(), Response> {
    match actor {
        Actor::None => Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "authentication required" })),
        )
            .into_response()),
        Actor::Agent { .. } => Err(board_access_required(state, uri)),
        Actor::Board {
            source,
            instance_admin,
            ..
        } => {
            if *source != BoardSource::LocalImplicit && !instance_admin {
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "Instance admin access required" })),
                )
                    .into_response());
            }
            if plugins_hidden(state) {
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "error": "Plugin management is managed by the hosting operator on this instance",
                        "code": "settings_operator_managed",
                    })),
                )
                    .into_response());
            }
            Ok(())
        }
    }
}

// -- record serializer ----------------------------------------------------------

fn json_text(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or(Value::Null)
}

fn plugin_record(row: &PluginRow) -> Value {
    json!({
        "id": row.id,
        "pluginKey": row.plugin_key,
        "packageName": row.package_name,
        "version": row.version,
        "apiVersion": row.api_version,
        "categories": json_text(&row.categories),
        "manifestJson": json_text(&row.manifest_json),
        "status": row.status,
        "installOrder": row.install_order,
        "packagePath": row.package_path,
        "lastError": row.last_error,
        "installedAt": row.installed_at,
        "updatedAt": row.updated_at,
    })
}

fn plugin_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "Plugin not found" })),
    )
        .into_response()
}

async fn resolve(state: &AppState, reference: &str) -> Result<Option<PluginRow>, ApiError> {
    Ok(state.store.resolve_plugin(reference).await?)
}

// -- read handlers ---------------------------------------------------------------

async fn list_plugins(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
    Query(params): Query<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    gate!(board_org_gate(&state, &actor, &uri));
    let raw_status = params
        .iter()
        .find(|(key, _)| key == "status")
        .map(|(_, v)| v.clone());
    let rows = match &raw_status {
        Some(status) => {
            if !PLUGIN_STATUSES.contains(&status.as_str()) {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": format!(
                            "Invalid status '{status}'. Must be one of: {}",
                            PLUGIN_STATUSES.join(", ")
                        ),
                    })),
                )
                    .into_response());
            }
            state.store.list_plugins(Some(status)).await?
        }
        None => state
            .store
            .list_plugins(None)
            .await?
            .into_iter()
            .filter(|row| row.status != "uninstalled")
            .collect(),
    };
    // list_plugins(None) in the store returns all rows; the
    // no-status arm follows TS listInstalled (excludes uninstalled).
    Ok(Json(Value::Array(rows.iter().map(plugin_record).collect())).into_response())
}

async fn get_plugin(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
    Path(plugin_id): Path<String>,
) -> Result<Response, ApiError> {
    gate!(board_org_gate(&state, &actor, &uri));
    let Some(row) = resolve(&state, &plugin_id).await? else {
        return Ok(plugin_not_found());
    };
    let supports = supports_config_test(&state, &row).await;
    let mut body = plugin_record(&row);
    body["supportsConfigTest"] = json!(supports);
    Ok(Json(body).into_response())
}

async fn supports_config_test(state: &AppState, row: &PluginRow) -> bool {
    let Ok(manifests) = state.plugins.discover().await else {
        return false;
    };
    manifests
        .iter()
        .any(|m| m.id == row.plugin_key && m.capabilities.iter().any(|c| c == "validateConfig"))
}

async fn get_plugin_health(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
    Path(plugin_id): Path<String>,
) -> Result<Response, ApiError> {
    gate!(board_org_gate(&state, &actor, &uri));
    let Some(row) = resolve(&state, &plugin_id).await? else {
        return Ok(plugin_not_found());
    };
    Ok(Json(plugin_health_body(&row)).into_response())
}

/// Shared health body (W3-39 U5: TS dashboard reuses the same
/// checks as GET /health — registry/manifest/status, plus
/// error_state only when lastError is set).
fn plugin_health_body(row: &PluginRow) -> Value {
    let manifest = json_text(&row.manifest_json);
    let has_valid_manifest = manifest
        .as_object()
        .and_then(|obj| obj.get("id"))
        .is_some_and(|v| !v.is_null());
    let is_ready = row.status == "ready";
    let has_no_error = row.last_error.is_none();
    let mut checks = vec![
        json!({ "name": "registry", "passed": true, "message": "Plugin found in registry" }),
        json!({
            "name": "manifest",
            "passed": has_valid_manifest,
            "message": if has_valid_manifest { "Manifest is valid" } else { "Manifest is invalid or missing" },
        }),
        json!({ "name": "status", "passed": is_ready, "message": format!("Current status: {}", row.status) }),
    ];
    if !has_no_error {
        checks.push(json!({
            "name": "error_state",
            "passed": false,
            "message": row.last_error.clone().unwrap_or_default(),
        }));
    }
    let mut body = json!({
        "pluginId": row.id,
        "status": row.status,
        "healthy": is_ready && has_valid_manifest && has_no_error,
        "checks": checks,
    });
    if let Some(last_error) = &row.last_error {
        body["lastError"] = json!(last_error);
    }
    body
}

async fn list_ui_contributions(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
) -> Result<Response, ApiError> {
    gate!(board_org_gate(&state, &actor, &uri));
    let rows = state.store.list_plugins(Some("ready")).await?;
    let mut out = Vec::new();
    for row in &rows {
        let manifest = json_text(&row.manifest_json);
        let Some(manifest_obj) = manifest.as_object() else {
            continue;
        };
        let slots = manifest_obj
            .get("ui")
            .and_then(|ui| ui.get("slots"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        let mut launchers: Vec<Value> = Vec::new();
        for key in ["launchers"] {
            if let Some(Value::Array(items)) = manifest_obj.get(key) {
                launchers.extend(items.iter().cloned());
            }
        }
        if let Some(Value::Array(items)) = manifest_obj.get("ui").and_then(|ui| ui.get("launchers"))
        {
            launchers.extend(items.iter().cloned());
        }
        let has_slots = slots.as_array().is_some_and(|a| !a.is_empty());
        if !has_slots && launchers.is_empty() {
            continue;
        }
        out.push(json!({
            "pluginId": row.id,
            "pluginKey": row.plugin_key,
            "displayName": manifest_obj.get("displayName").cloned().unwrap_or(Value::Null),
            "version": row.version,
            "updatedAt": row.updated_at,
            "uiEntryFile": "index.js",
            "slots": slots,
            "launchers": launchers,
        }));
    }
    Ok(Json(Value::Array(out)).into_response())
}

// -- examples scan ---------------------------------------------------------------

fn examples_root() -> std::path::PathBuf {
    if let Ok(raw) = std::env::var("PAPERCLIP_EXAMPLES_ROOT")
        && !raw.trim().is_empty()
    {
        return std::path::PathBuf::from(raw.trim());
    }
    if let Ok(raw) = std::env::var("PAPERCLIP_BUNDLED_PLUGIN_ROOT")
        && !raw.trim().is_empty()
    {
        return std::path::PathBuf::from(raw.trim());
    }
    std::env::current_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
        .join("packages")
        .join("plugins")
}

fn find_package_jsons(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    fn walk(dir: &std::path::Path, depth: usize, out: &mut Vec<std::path::PathBuf>) {
        if depth > 4 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == "node_modules" || name == "dist" {
                continue;
            }
            let path = entry.path();
            if path.is_file() && name == "package.json" {
                out.push(path);
            } else if path.is_dir() {
                walk(&path, depth + 1, out);
            }
        }
    }
    let mut out = Vec::new();
    if root.is_dir() {
        walk(root, 0, &mut out);
    }
    out
}

/// TS `firstStringLiteral`: `key: "value"` / `'value'` / `` `value` ``
/// after the first `key:` occurrence.
fn first_string_literal(source: &str, key: &str) -> Option<String> {
    let needle = format!("{key}:");
    let start = source.find(&needle)? + needle.len();
    let rest = &source[start..];
    let quote_start = rest.find(['"', '\'', '`'])?;
    let quote = rest[quote_start..].chars().next()?;
    let after = &rest[quote_start + quote.len_utf8()..];
    let end = after.find(quote)?;
    Some(after[..end].to_owned())
}

fn plugin_id_from_source(source: &str) -> Option<String> {
    if let Some(idx) = source.find("PLUGIN_ID") {
        let rest = &source[idx..];
        if let Some(eq) = rest.find('=') {
            let tail = &rest[eq + 1..];
            if let Some(q) = tail.find(['"', '\'', '`']) {
                let quote = tail[q..].chars().next()?;
                let after = &tail[q + quote.len_utf8()..];
                if let Some(end) = after.find(quote) {
                    return Some(after[..end].to_owned());
                }
            }
        }
    }
    first_string_literal(source, "id")
}

fn title_case_plugin_name(package_name: &str) -> String {
    let local = package_name.rsplit('/').next().unwrap_or(package_name);
    let local = local
        .strip_prefix("paperclip-plugin-")
        .or_else(|| local.strip_prefix("plugin-"))
        .unwrap_or(local);
    local
        .split('-')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn bundled_metadata(
    package_root: &std::path::Path,
    pkg: &Value,
) -> (Option<String>, Option<String>, Option<String>) {
    let Some(manifest_path) = pkg
        .get("paperclipPlugin")
        .and_then(|plugin| plugin.get("manifest"))
        .and_then(Value::as_str)
    else {
        return (None, None, None);
    };
    let source_path = manifest_path
        .strip_prefix("./dist/")
        .map(|rest| format!("./src/{rest}"))
        .unwrap_or_else(|| manifest_path.to_owned());
    let source_path = source_path
        .strip_suffix(".js")
        .unwrap_or(&source_path)
        .to_owned();
    let base = package_root.join(&source_path);
    let mut source: Option<String> = None;
    for candidate in [
        format!("{}.ts", base.display()),
        base.display().to_string(),
        format!("{}.js", base.display()),
    ] {
        if let Ok(text) = std::fs::read_to_string(&candidate) {
            source = Some(text);
            break;
        }
    }
    let Some(source) = source else {
        return (None, None, None);
    };
    (
        plugin_id_from_source(&source),
        first_string_literal(&source, "displayName"),
        first_string_literal(&source, "description"),
    )
}

fn has_built_entrypoints(package_root: &std::path::Path, pkg: &Value) -> bool {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(main) = pkg
        .get("paperclipPlugin")
        .and_then(|plugin| plugin.get("main"))
        .and_then(Value::as_str)
    {
        candidates.push(main.to_owned());
    }
    if let Some(main) = pkg.get("main").and_then(Value::as_str) {
        candidates.push(main.to_owned());
    }
    if candidates.is_empty() {
        return package_root.join("dist").join("index.js").exists();
    }
    candidates
        .iter()
        .all(|candidate| package_root.join(candidate).exists())
}

async fn list_examples(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
) -> Result<Response, ApiError> {
    gate!(board_org_gate(&state, &actor, &uri));
    let root = examples_root();
    let repo_root = root
        .parent()
        .and_then(|path| path.parent())
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| root.clone());
    const EXPERIMENTAL: [&str; 3] = [
        "@paperclipai/plugin-llm-wiki",
        "@paperclipai/plugin-modal",
        "@paperclipai/plugin-workspace-diff",
    ];
    let mut entries: Vec<Value> = Vec::new();
    for package_json in find_package_jsons(&root) {
        let Ok(text) = std::fs::read_to_string(&package_json) else {
            continue;
        };
        let Ok(pkg) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some(paperclip_plugin) = pkg.get("paperclipPlugin").filter(|v| v.is_object()) else {
            continue;
        };
        let _ = paperclip_plugin;
        let Some(package_name) = pkg
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        let Some(package_root) = package_json.parent() else {
            continue;
        };
        let (plugin_key, display_name, description) = bundled_metadata(package_root, &pkg);
        let root_string = package_root.to_string_lossy();
        let tag = if root_string.contains("/examples/") || root_string.contains("\\examples\\") {
            "example"
        } else {
            "first-party"
        };
        let experimental = EXPERIMENTAL.contains(&package_name)
            || root_string.contains("/sandbox-providers/")
            || root_string.contains("\\sandbox-providers\\")
            || package_name.contains("sandbox");
        let relative = package_root
            .strip_prefix(&repo_root)
            .unwrap_or(package_root)
            .to_string_lossy()
            .into_owned();
        entries.push(json!({
            "packageName": package_name,
            "pluginKey": plugin_key.unwrap_or_else(|| package_name.to_owned()),
            "displayName": display_name.unwrap_or_else(|| title_case_plugin_name(package_name)),
            "description": description.unwrap_or_else(|| format!("Bundled Paperclip plugin from {relative}.")),
            "localPath": root_string,
            "tag": tag,
            "experimental": experimental,
            "hasBuiltEntrypoints": has_built_entrypoints(package_root, &pkg),
        }));
    }
    entries.sort_by(|a, b| {
        let tag_rank = |entry: &Value| if entry["tag"] == "first-party" { 0 } else { 1 };
        tag_rank(a).cmp(&tag_rank(b)).then_with(|| {
            a["displayName"]
                .as_str()
                .unwrap_or("")
                .cmp(b["displayName"].as_str().unwrap_or(""))
        })
    });
    Ok(Json(Value::Array(entries)).into_response())
}

// -- audit -----------------------------------------------------------------------

fn board_actor_id(actor: &Actor) -> String {
    match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => user_id.to_string(),
        _ => "local-board".to_owned(),
    }
}

/// TS `logPluginMutationActivity`: fan out to every company
/// (entity `plugin`). Live event `plugin.ui.updated` deferred
/// (no global publisher substrate in Rust yet).
async fn log_plugin_activity(
    state: &AppState,
    actor: &Actor,
    action: &str,
    plugin_id: Uuid,
    details: Value,
) -> Result<(), ApiError> {
    let companies = state.store.list_companies().await?;
    let actor_id = board_actor_id(actor);
    for company in &companies {
        state
            .store
            .log_activity(
                company.id,
                "user",
                &actor_id,
                action,
                "plugin",
                &plugin_id.to_string(),
                None,
                None,
                &details,
            )
            .await?;
    }
    Ok(())
}

// -- cloud floors + local path guard ------------------------------------------------

fn cloud_managed() -> bool {
    let token = std::env::var("PAPERCLIP_CLOUD_TENANT_SERVER_TOKEN")
        .map(|raw| !raw.trim().is_empty())
        .unwrap_or(false);
    token || std::env::var_os("PAPERCLIP_MANAGED_CONFIG").is_some()
}

fn bundled_root() -> std::path::PathBuf {
    if let Ok(raw) = std::env::var("PAPERCLIP_BUNDLED_PLUGIN_ROOT") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return std::path::PathBuf::from(trimmed);
        }
    }
    examples_root()
}

/// TS `canonicalizeLocalPluginPath` reasons verbatim.
fn canonicalize_local_plugin_path(raw: &str) -> Result<std::path::PathBuf, String> {
    if raw.contains('\0') {
        return Err("path contains a null byte".to_owned());
    }
    let absolute = if std::path::Path::new(raw).is_absolute() {
        std::path::PathBuf::from(raw)
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .join(raw)
    };
    let canonical = std::fs::canonicalize(&absolute)
        .map_err(|_| format!("path does not exist: {}", absolute.display()))?;
    let metadata = std::fs::metadata(&canonical)
        .map_err(|_| format!("path is not readable: {}", canonical.display()))?;
    if !metadata.is_dir() {
        return Err(format!("path is not a directory: {}", canonical.display()));
    }
    Ok(canonical)
}

fn is_within_bundled_root(canonical_path: &std::path::Path) -> bool {
    let Ok(root) = std::fs::canonicalize(bundled_root()) else {
        return false;
    };
    match canonical_path.strip_prefix(&root) {
        Ok(relative) => !relative.as_os_str().is_empty(),
        Err(_) => false,
    }
}

fn bad_request(message: String) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": message }))).into_response()
}

// -- write handlers -------------------------------------------------------------------

async fn install_plugin_route(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    gate!(write_gate(&state, &actor, &uri));
    let object = body.as_object();
    let get = |key: &str| object.and_then(|map| map.get(key));
    let package_name = get("packageName");
    let Some(package_name) = package_name.filter(|v| v.as_str().is_some()) else {
        return Ok(bad_request(
            "packageName is required and must be a string".to_owned(),
        ));
    };
    let package_name = package_name.as_str().expect("string checked");
    if let Some(version) = get("version")
        && !version.is_string()
    {
        return Ok(bad_request(
            "version must be a string if provided".to_owned(),
        ));
    }
    if let Some(is_local) = get("isLocalPath")
        && !is_local.is_boolean()
    {
        return Ok(bad_request(
            "isLocalPath must be a boolean if provided".to_owned(),
        ));
    }
    let is_local_path = get("isLocalPath").and_then(Value::as_bool).unwrap_or(false);
    let trimmed = package_name.trim();
    if trimmed.is_empty() {
        return Ok(bad_request("packageName cannot be empty".to_owned()));
    }
    if !is_local_path && trimmed.chars().any(|ch| "<>:\"|?*".contains(ch)) {
        return Ok(bad_request(
            "packageName contains invalid characters".to_owned(),
        ));
    }
    let cloud = cloud_managed();
    if cloud && !is_local_path {
        return Ok((
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "npm installs are disabled on cloud-managed instances; only plugins bundled with the application may be installed"
            })),
        )
            .into_response());
    }
    if is_local_path {
        match canonicalize_local_plugin_path(trimmed) {
            Err(reason) => {
                return Ok(bad_request(format!("Invalid localPath: {reason}")));
            }
            Ok(canonical) => {
                if cloud && !is_within_bundled_root(&canonical) {
                    return Ok((
                        StatusCode::FORBIDDEN,
                        Json(json!({
                            "error": "cloud-managed instances may only install plugins from the bundled plugin catalog"
                        })),
                    )
                        .into_response());
                }
            }
        }
    }
    // Loud deferral: loader execution (fetch + validate +
    // register + activate) is W3-37. Never fake success.
    Ok(bad_request(
        "Plugin installation is not available in this build".to_owned(),
    ))
}

async fn delete_plugin(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
    Path(plugin_id): Path<String>,
    Query(params): Query<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    gate!(write_gate(&state, &actor, &uri));
    let purge = params
        .iter()
        .find(|(key, _)| key == "purge")
        .is_some_and(|(_, value)| value == "true");
    let Some(row) = resolve(&state, &plugin_id).await? else {
        return Ok(plugin_not_found());
    };
    if row.status == "uninstalled" && !purge {
        return Ok(bad_request(format!(
            "Plugin {} is already uninstalled. Use removeData=true to permanently delete it.",
            row.plugin_key
        )));
    }
    let Some(result) = state.store.uninstall_plugin(row.id, purge).await? else {
        return Ok(plugin_not_found());
    };
    log_plugin_activity(
        &state,
        &actor,
        "plugin.uninstalled",
        row.id,
        json!({ "pluginId": row.id, "pluginKey": row.plugin_key, "purge": purge }),
    )
    .await?;
    Ok(Json(plugin_record(&result)).into_response())
}

async fn enable_plugin(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
    Path(plugin_id): Path<String>,
) -> Result<Response, ApiError> {
    gate!(write_gate(&state, &actor, &uri));
    let Some(row) = resolve(&state, &plugin_id).await? else {
        return Ok(plugin_not_found());
    };
    if !matches!(
        row.status.as_str(),
        "disabled" | "error" | "upgrade_pending"
    ) {
        return Ok(bad_request(format!(
            "Cannot enable plugin in status '{}'. Plugin must be in 'disabled', 'error', or 'upgrade_pending' status to be enabled.",
            row.status
        )));
    }
    let result = state
        .store
        .update_plugin_status_if(row.id, &row.status, "ready", None)
        .await?
        .ok_or_else(|| ApiError::internal("plugin status changed concurrently"))?;
    // W3-39 Q6 enable sync hook: declarations from the stored
    // manifest, no worker needed. Warn-only (never blocks enable).
    let declarations = crate::plugin_jobs::declarations_from_manifest_json(&result.manifest_json);
    if let Err(err) = state
        .store
        .sync_job_declarations(result.id, &declarations)
        .await
    {
        tracing::warn!(plugin = %result.plugin_key, error = %err, "enable job declaration sync failed");
    }
    log_plugin_activity(
        &state,
        &actor,
        "plugin.enabled",
        row.id,
        json!({ "pluginId": row.id, "pluginKey": result.plugin_key, "version": result.version }),
    )
    .await?;
    Ok(Json(plugin_record(&result)).into_response())
}

async fn disable_plugin(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
    Path(plugin_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    gate!(write_gate(&state, &actor, &uri));
    let Some(row) = resolve(&state, &plugin_id).await? else {
        return Ok(plugin_not_found());
    };
    if row.status != "ready" {
        return Ok(bad_request(format!(
            "Cannot disable plugin in status '{}'. Plugin must be in 'ready' status to be disabled.",
            row.status
        )));
    }
    let reason = body.get("reason").filter(|value| !value.is_null()).cloned();
    let reason_text = reason.as_ref().and_then(Value::as_str).map(str::to_owned);
    let result = state
        .store
        .update_plugin_status_if(row.id, &row.status, "disabled", reason_text.as_deref())
        .await?
        .ok_or_else(|| ApiError::internal("plugin status changed concurrently"))?;
    log_plugin_activity(
        &state,
        &actor,
        "plugin.disabled",
        row.id,
        json!({
            "pluginId": row.id,
            "pluginKey": result.plugin_key,
            "reason": reason.unwrap_or(Value::Null),
        }),
    )
    .await?;
    Ok(Json(plugin_record(&result)).into_response())
}

// -- config + bridge helpers (W3-37) -------------------------------------------

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

/// TS `assertCompanyAccess` (board/agent message split).
fn company_access_denied(actor: &Actor, cid: Option<Uuid>) -> Option<Response> {
    match actor {
        Actor::None => Some(json_error(StatusCode::UNAUTHORIZED, "Unauthorized")),
        Actor::Agent { company_id, .. } => {
            if cid == Some(*company_id) {
                None
            } else {
                Some(json_error(
                    StatusCode::FORBIDDEN,
                    "Agent key cannot access another company",
                ))
            }
        }
        Actor::Board { .. } => {
            let allowed = cid.is_some_and(|cid| actor.can_access_company(cid));
            if allowed {
                None
            } else {
                Some(json_error(
                    StatusCode::FORBIDDEN,
                    "User does not have access to this company",
                ))
            }
        }
    }
}

/// TS `requirePluginConfigCompanyId`: required non-blank string,
/// trimmed, then company access.
fn require_config_company(actor: &Actor, raw: Option<&Value>) -> Result<Uuid, Response> {
    let Some(text) = raw.and_then(Value::as_str) else {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "\"companyId\" is required and must be a non-empty string",
        ));
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "\"companyId\" is required and must be a non-empty string",
        ));
    }
    let parsed = Uuid::parse_str(trimmed).ok();
    if let Some(denied) = company_access_denied(actor, parsed) {
        return Err(denied);
    }
    parsed.ok_or_else(|| {
        json_error(
            StatusCode::FORBIDDEN,
            "User does not have access to this company",
        )
    })
}

/// TS `assertPluginBridgeScope`.
fn bridge_scope(
    state: &AppState,
    actor: &Actor,
    uri: &Uri,
    raw: Option<&Value>,
) -> Result<Option<Uuid>, Response> {
    match raw {
        None | Some(Value::Null) => match actor {
            Actor::Agent { .. } => Err(board_access_required(state, uri)),
            Actor::Board {
                source,
                instance_admin,
                ..
            } => {
                if *source == BoardSource::LocalImplicit || *instance_admin {
                    Ok(None)
                } else {
                    Err(json_error(
                        StatusCode::FORBIDDEN,
                        "Instance admin access required",
                    ))
                }
            }
            Actor::None => Err(json_error(
                StatusCode::UNAUTHORIZED,
                "authentication required",
            )),
        },
        Some(text) => {
            let Some(text) = text.as_str() else {
                return Err(json_error(
                    StatusCode::BAD_REQUEST,
                    "\"companyId\" must be a non-empty string when provided",
                ));
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Err(json_error(
                    StatusCode::BAD_REQUEST,
                    "\"companyId\" must be a non-empty string when provided",
                ));
            }
            let parsed = Uuid::parse_str(trimmed).ok();
            if let Some(denied) = company_access_denied(actor, parsed) {
                return Err(denied);
            }
            parsed
                .ok_or_else(|| {
                    json_error(
                        StatusCode::FORBIDDEN,
                        "User does not have access to this company",
                    )
                })
                .map(Some)
        }
    }
}

fn bridge_error_response(code: &str, message: &str) -> Response {
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({ "code": code, "message": message })),
    )
        .into_response()
}

/// TS `mapRpcErrorToBridgeError` (no `details` data in Rust RPC
/// errors, so the field is omitted).
fn map_bridge_error(err: &crate::plugin_worker::PluginError) -> Response {
    use crate::plugin_worker::PluginError;
    let (code, message): (&str, String) = match err {
        PluginError::Rpc { code, message } => {
            let mapped = match *code {
                -32000 => "WORKER_UNAVAILABLE",
                -32001 => "CAPABILITY_DENIED",
                -32005 => "INVOCATION_SCOPE_DENIED",
                -32003 => "TIMEOUT",
                -32002 => "WORKER_ERROR",
                _ => "UNKNOWN",
            };
            (mapped, message.clone())
        }
        PluginError::WorkerUnavailable(message) => ("WORKER_UNAVAILABLE", message.clone()),
        PluginError::NotRunning(id) => (
            "WORKER_UNAVAILABLE",
            format!("plugin worker {id} is not running"),
        ),
        PluginError::NotFound(id) => (
            "WORKER_UNAVAILABLE",
            format!("plugin worker {id} is not running"),
        ),
        PluginError::Timeout(method) => (
            "TIMEOUT",
            format!("timeout waiting for worker reply to {method}"),
        ),
        other => ("UNKNOWN", other.to_string()),
    };
    bridge_error_response(code, &message)
}

fn perform_action_actor_context(actor: &Actor, scoped_company: Option<Uuid>) -> Value {
    let company = scoped_company.map(|cid| json!(cid.to_string()));
    match actor {
        Actor::Agent {
            agent_id, run_id, ..
        } => json!({
            "type": "agent",
            "userId": Value::Null,
            "agentId": agent_id,
            "runId": run_id.map(|id| json!(id.to_string())).unwrap_or(Value::Null),
            "companyId": company.unwrap_or(Value::Null),
        }),
        Actor::Board { user_id, .. } => json!({
            "type": "user",
            "userId": if user_id.is_nil() { Value::Null } else { json!(user_id.to_string()) },
            "agentId": Value::Null,
            "runId": Value::Null,
            "companyId": company.unwrap_or(Value::Null),
        }),
        Actor::None => json!({
            "type": "system",
            "userId": Value::Null,
            "agentId": Value::Null,
            "runId": Value::Null,
            "companyId": company.unwrap_or(Value::Null),
        }),
    }
}

fn config_record(plugin_row_id: Uuid, row: &paperclip_db::PluginConfigRow) -> Value {
    json!({
        "id": row.id,
        "pluginId": plugin_row_id,
        "companyId": row.company_id,
        "configJson": row.config_json,
        "lastError": row.last_error,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

fn instance_config_schema(row: &PluginRow) -> Option<Value> {
    let manifest = json_text(&row.manifest_json);
    let schema = manifest.get("instanceConfigSchema")?;
    match schema.as_object() {
        Some(obj) if !obj.is_empty() => Some(schema.clone()),
        _ => None,
    }
}

fn schema_rejection(errors: &[crate::plugin_config_validator::ConfigFieldError]) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": "Configuration does not match the plugin's instanceConfigSchema",
            "fieldErrors": errors
                .iter()
                .map(|e| json!({ "field": e.field, "message": e.message }))
                .collect::<Vec<_>>(),
        })),
    )
        .into_response()
}

/// TS `validatePluginSecretRefsForCompany` (deduped by secret).
async fn validate_secret_refs_for_company(
    state: &AppState,
    company_id: Uuid,
    refs: &[crate::plugin_host::plugin_secrets::PluginConfigSecretRefBinding],
) -> Result<(), String> {
    let mut checked: Vec<Uuid> = Vec::new();
    for binding in refs {
        if checked.contains(&binding.secret_id) {
            continue;
        }
        checked.push(binding.secret_id);
        let secret = state
            .store
            .get_secret(binding.secret_id)
            .await
            .map_err(|err| err.to_string())?;
        match secret {
            Some(secret) if secret.company_id == company_id => {
                if secret.status == "deleted" {
                    return Err("Plugin config references a deleted secret".to_owned());
                }
            }
            _ => {
                return Err(
                    "Plugin config references a secret outside the selected company".to_owned(),
                );
            }
        }
    }
    Ok(())
}

async fn upgrade_plugin(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
    Path(plugin_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    gate!(write_gate(&state, &actor, &uri));
    let Some(row) = resolve(&state, &plugin_id).await? else {
        return Ok(plugin_not_found());
    };
    if row.status != "ready" && row.status != "upgrade_pending" {
        return Ok(bad_request(format!(
            "Cannot upgrade plugin in status '{}'. Plugin must be in 'ready' or 'upgrade_pending' status to be upgraded.",
            row.status
        )));
    }
    // No package fetch in W3-36 (loader deferred): the row is
    // returned unchanged; capability-escalation detection needs
    // the new manifest and lands with execution (W3-37).
    let target_version = body.get("version").cloned().unwrap_or(Value::Null);
    log_plugin_activity(
        &state,
        &actor,
        "plugin.upgraded",
        row.id,
        json!({
            "pluginId": row.id,
            "pluginKey": row.plugin_key,
            "previousVersion": row.version,
            "version": row.version,
            "targetVersion": target_version,
        }),
    )
    .await?;
    Ok(Json(plugin_record(&row)).into_response())
}

// -- config handlers (W3-37) -----------------------------------------------------

fn query_company_value(query: &[(String, String)]) -> Option<Value> {
    query
        .iter()
        .find(|(key, _)| key == "companyId")
        .map(|(_, value)| Value::String(value.clone()))
}

async fn get_plugin_config(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
    Path(plugin_id): Path<String>,
    Query(query): Query<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    gate!(board_org_gate(&state, &actor, &uri));
    let company_id = match require_config_company(&actor, query_company_value(&query).as_ref()) {
        Ok(cid) => cid,
        Err(resp) => return Ok(resp),
    };
    let Some(row) = resolve(&state, &plugin_id).await? else {
        return Ok(plugin_not_found());
    };
    let cfg = state
        .store
        .get_plugin_config_row(&row.plugin_key, company_id)
        .await?;
    match cfg {
        Some(cfg) => Ok(Json(config_record(row.id, &cfg)).into_response()),
        None => Ok(Json(Value::Null).into_response()),
    }
}

fn config_object(body: &Value) -> Result<Value, Response> {
    match body.get("configJson") {
        Some(value @ Value::Object(_)) => Ok(value.clone()),
        _ => Err(json_error(
            StatusCode::BAD_REQUEST,
            "\"configJson\" is required and must be an object",
        )),
    }
}

async fn save_plugin_config(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
    Path(plugin_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    gate!(write_gate(&state, &actor, &uri));
    let Some(row) = resolve(&state, &plugin_id).await? else {
        return Ok(plugin_not_found());
    };
    let company_id = match require_config_company(&actor, body.get("companyId")) {
        Ok(cid) => cid,
        Err(resp) => return Ok(resp),
    };
    let mut config = match config_object(&body) {
        Ok(cfg) => cfg,
        Err(resp) => return Ok(resp),
    };
    // devUiUrl strip predicate (TS): kept only for board
    // instance admins — write_gate already narrowed to that set.
    let keep_dev_ui_url = matches!(&actor, Actor::Board { source, instance_admin, .. }
        if *source == BoardSource::LocalImplicit || *instance_admin);
    if !keep_dev_ui_url && let Some(obj) = config.as_object_mut() {
        obj.remove("devUiUrl");
    }
    let schema = instance_config_schema(&row);
    if let Some(schema) = &schema
        && let Err(errors) =
            crate::plugin_config_validator::validate_instance_config(&config, schema)
    {
        return Ok(schema_rejection(&errors));
    }
    // TS catch-all: every error inside this block becomes 400.
    let saved: Result<Value, String> = async {
        let refs = crate::plugin_host::plugin_secrets::extract_secret_ref_bindings(
            &config,
            schema.as_ref(),
        )?;
        validate_secret_refs_for_company(&state, company_id, &refs).await?;
        let secret_ref_count = refs.len();
        let ref_values: Vec<Value> = refs.iter().map(|binding| binding.to_value()).collect();
        state
            .store
            .sync_and_set_plugin_config(&row.plugin_key, company_id, &config, &ref_values)
            .await
            .map_err(|err| err.to_string())?;
        let stored = state
            .store
            .get_plugin_config_row(&row.plugin_key, company_id)
            .await
            .map_err(|err| err.to_string())?
            .ok_or_else(|| "plugin config row missing after upsert".to_owned())?;
        let config_key_count = config.as_object().map(|obj| obj.len()).unwrap_or(0);
        log_plugin_activity(
            &state,
            &actor,
            "plugin.config.updated",
            row.id,
            json!({
                "pluginId": row.id,
                "pluginKey": row.plugin_key,
                "companyId": company_id,
                "secretRefCount": secret_ref_count,
                "configKeyCount": config_key_count,
            }),
        )
        .await
        .map_err(|err| err.to_string())?;
        Ok(config_record(row.id, &stored))
    }
    .await;
    let record = match saved {
        Ok(record) => record,
        Err(message) => return Ok(bad_request(message)),
    };
    // configChanged delivery is non-fatal (TS), restart on
    // METHOD_NOT_IMPLEMENTED handled inside notify.
    let _ = state
        .plugins
        .notify_config_changed(&row.plugin_key, company_id, &config)
        .await;
    Ok(Json(record).into_response())
}

async fn test_plugin_config(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
    Path(plugin_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    gate!(board_org_gate(&state, &actor, &uri));
    if plugins_hidden(&state) {
        return Ok((
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "Plugin management is managed by the hosting operator on this instance",
                "code": "settings_operator_managed",
            })),
        )
            .into_response());
    }
    let Some(row) = resolve(&state, &plugin_id).await? else {
        return Ok(plugin_not_found());
    };
    if row.status != "ready" {
        return Ok(bad_request(format!(
            "Plugin is not ready (current status: {})",
            row.status
        )));
    }
    let company_id = match require_config_company(&actor, body.get("companyId")) {
        Ok(cid) => cid,
        Err(resp) => return Ok(resp),
    };
    let config = match config_object(&body) {
        Ok(cfg) => cfg,
        Err(resp) => return Ok(resp),
    };
    let schema = instance_config_schema(&row);
    if let Some(schema) = &schema
        && let Err(errors) =
            crate::plugin_config_validator::validate_instance_config(&config, schema)
    {
        return Ok(schema_rejection(&errors));
    }
    // Secret extract+validate only (no sync/upsert/activity).
    // Failures here land in the 502 UNKNOWN mapping (TS-derived).
    let checked: Result<(), String> = async {
        let refs = crate::plugin_host::plugin_secrets::extract_secret_ref_bindings(
            &config,
            schema.as_ref(),
        )?;
        validate_secret_refs_for_company(&state, company_id, &refs).await
    }
    .await;
    if let Err(message) = checked {
        return Ok(bridge_error_response("UNKNOWN", &message));
    }
    match state
        .plugins
        .call(
            &row.plugin_key,
            None,
            "validateConfig",
            json!({ "config": config }),
            None,
        )
        .await
    {
        Ok(result) => {
            if result.get("ok").and_then(Value::as_bool) == Some(true) {
                let mut body = json!({ "valid": true });
                if let Some(Value::Array(warnings)) = result.get("warnings")
                    && !warnings.is_empty()
                {
                    let joined = warnings
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("; ");
                    body["message"] = json!(format!("Warnings: {joined}"));
                }
                Ok(Json(body).into_response())
            } else {
                let message = result
                    .get("errors")
                    .and_then(Value::as_array)
                    .map(|errors| {
                        let joined = errors
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join("; ");
                        if joined.is_empty() {
                            "Configuration validation failed.".to_owned()
                        } else {
                            joined
                        }
                    })
                    .unwrap_or_else(|| "Configuration validation failed.".to_owned());
                Ok(Json(json!({ "valid": false, "message": message })).into_response())
            }
        }
        Err(crate::plugin_worker::PluginError::Rpc { code, .. })
            if code == crate::plugin_host::METHOD_NOT_IMPLEMENTED =>
        {
            Ok(Json(json!({
                "valid": false,
                "supported": false,
                "message": "This plugin does not support configuration testing.",
            }))
            .into_response())
        }
        Err(err) => Ok(map_bridge_error(&err)),
    }
}

// -- bridge handlers (W3-37) -------------------------------------------------------

fn ready_gate(row: &PluginRow) -> Result<(), Response> {
    if row.status == "ready" {
        Ok(())
    } else {
        Err(bridge_error_response(
            "WORKER_UNAVAILABLE",
            &format!("Plugin is not ready (current status: {})", row.status),
        ))
    }
}

async fn bridge_data_inner(
    state: &AppState,
    actor: &Actor,
    uri: &Uri,
    plugin_ref: &str,
    key: Option<String>,
    body: &Value,
) -> Result<Response, ApiError> {
    gate!(board_org_gate(state, actor, uri));
    let Some(row) = resolve(state, plugin_ref).await? else {
        return Ok(plugin_not_found());
    };
    if let Err(resp) = ready_gate(&row) {
        return Ok(resp);
    }
    let Some(key) = key.filter(|key| !key.is_empty()) else {
        return Ok(json_error(
            StatusCode::BAD_REQUEST,
            "\"key\" is required and must be a string",
        ));
    };
    let company_id = match bridge_scope(state, actor, uri, body.get("companyId")) {
        Ok(cid) => cid,
        Err(resp) => return Ok(resp),
    };
    let mut params = json!({ "key": key });
    if let Some(cid) = company_id {
        params["companyId"] = json!(cid.to_string());
    }
    params["params"] = body.get("params").cloned().unwrap_or_else(|| json!({}));
    params["renderEnvironment"] = body
        .get("renderEnvironment")
        .cloned()
        .unwrap_or(Value::Null);
    match state
        .plugins
        .call(&row.plugin_key, company_id, "getData", params, None)
        .await
    {
        Ok(data) => Ok(Json(json!({ "data": data })).into_response()),
        Err(err) => Ok(map_bridge_error(&err)),
    }
}

async fn bridge_data(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
    Path(plugin_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let key = body.get("key").and_then(Value::as_str).map(str::to_owned);
    bridge_data_inner(&state, &actor, &uri, &plugin_id, key, &body).await
}

async fn bridge_data_keyed(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
    Path((plugin_id, key)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    bridge_data_inner(&state, &actor, &uri, &plugin_id, Some(key), &body).await
}

async fn bridge_action_inner(
    state: &AppState,
    actor: &Actor,
    uri: &Uri,
    plugin_ref: &str,
    key: Option<String>,
    body: &Value,
) -> Result<Response, ApiError> {
    if matches!(actor, Actor::None) {
        return Ok(json_error(
            StatusCode::UNAUTHORIZED,
            "authentication required",
        ));
    }
    let Some(row) = resolve(state, plugin_ref).await? else {
        return Ok(plugin_not_found());
    };
    if let Err(resp) = ready_gate(&row) {
        return Ok(resp);
    }
    let Some(key) = key.filter(|key| !key.is_empty()) else {
        return Ok(json_error(
            StatusCode::BAD_REQUEST,
            "\"key\" is required and must be a string",
        ));
    };
    let company_id = match bridge_scope(state, actor, uri, body.get("companyId")) {
        Ok(cid) => cid,
        Err(resp) => return Ok(resp),
    };
    let mut action_params = body.get("params").cloned().unwrap_or_else(|| json!({}));
    if let Some(cid) = company_id
        && let Some(obj) = action_params.as_object_mut()
    {
        obj.insert("companyId".to_owned(), json!(cid.to_string()));
    }
    let params = json!({
        "key": key,
        "params": action_params,
        "actorContext": perform_action_actor_context(actor, company_id),
        "renderEnvironment": body.get("renderEnvironment").cloned().unwrap_or(Value::Null),
    });
    match state
        .plugins
        .call(&row.plugin_key, company_id, "performAction", params, None)
        .await
    {
        Ok(data) => Ok(Json(json!({ "data": data })).into_response()),
        Err(err) => Ok(map_bridge_error(&err)),
    }
}

async fn bridge_action(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
    Path(plugin_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let key = body.get("key").and_then(Value::as_str).map(str::to_owned);
    bridge_action_inner(&state, &actor, &uri, &plugin_id, key, &body).await
}

async fn bridge_action_keyed(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
    Path((plugin_id, key)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    bridge_action_inner(&state, &actor, &uri, &plugin_id, Some(key), &body).await
}

/// TS-prod parity: the stream bus is never wired upstream, so
/// after the board-org gate this always answers 501. The
/// companyId/resolve/access steps behind it are unreachable
/// until a wired-bus follow-up lands.
async fn bridge_stream(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
    Path((_plugin_id, _channel)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    gate!(board_org_gate(&state, &actor, &uri));
    Ok(json_error(
        StatusCode::NOT_IMPLEMENTED,
        "Plugin stream bridge is not enabled",
    ))
}
// -- W3-39 operational reads (logs/runs/trigger/webhooks/dashboard) ---------

/// TS `pluginOperationalReadCompanyIds` (plugins.ts:721-729)
/// mapped onto `Actor::Board`: local-implicit or instance
/// admin -> instance-wide (`None`); other board -> own
/// memberships; non-board -> empty scope.
fn operational_company_ids(actor: &Actor) -> Option<Vec<Uuid>> {
    match actor {
        Actor::Board {
            source,
            instance_admin,
            memberships,
            ..
        } => {
            if *source == BoardSource::LocalImplicit || *instance_admin {
                None
            } else {
                Some(memberships.clone())
            }
        }
        _ => Some(Vec::new()),
    }
}

/// TS `assertInstanceAdmin` without the management-hidden
/// check (trigger route, plugins.ts:2733 — unlike writes).
fn instance_admin_gate(state: &AppState, actor: &Actor, uri: &Uri) -> Result<(), Response> {
    match actor {
        Actor::None => Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "authentication required" })),
        )
            .into_response()),
        Actor::Agent { .. } => Err(board_access_required(state, uri)),
        Actor::Board {
            source,
            instance_admin,
            ..
        } => {
            if *source == BoardSource::LocalImplicit || *instance_admin {
                Ok(())
            } else {
                Err((
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "Instance admin access required" })),
                )
                    .into_response())
            }
        }
    }
}

fn plugin_log_record(row: &paperclip_db::PluginLogRow) -> Value {
    json!({
        "id": row.id,
        "pluginId": row.plugin_id,
        "companyId": row.company_id,
        "level": row.level,
        "message": row.message,
        "meta": row.meta.as_deref().map(json_text).unwrap_or(Value::Null),
        "createdAt": row.created_at,
    })
}

fn plugin_job_run_record(row: &paperclip_db::PluginJobRunRow) -> Value {
    json!({
        "id": row.id,
        "jobId": row.job_id,
        "pluginId": row.plugin_id,
        "companyId": row.company_id,
        "trigger": row.trigger,
        "status": row.status,
        "durationMs": row.duration_ms,
        "error": row.error,
        "logs": json_text(&row.logs),
        "startedAt": row.started_at,
        "finishedAt": row.finished_at,
        "createdAt": row.created_at,
    })
}

fn query_value<'a>(query: &'a [(String, String)], key: &str) -> Option<&'a str> {
    query
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

/// GET /plugins/:pluginId/logs (plugins.ts:2256-2296): board-org
/// -> 404 -> clamp-never-400 limit, level equality, since
/// lower bound (invalid ignored), company-scoped.
async fn list_plugin_logs_route(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
    Path(plugin_id): Path<String>,
    Query(query): Query<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    gate!(board_org_gate(&state, &actor, &uri));
    let Some(row) = resolve(&state, &plugin_id).await? else {
        return Ok(plugin_not_found());
    };
    let parsed = query_value(&query, "limit").and_then(|raw| raw.parse::<i64>().ok());
    let limit = match parsed {
        None | Some(0) => 25,
        Some(n) => n.clamp(1, 500),
    };
    let level = query_value(&query, "level").filter(|text| !text.is_empty());
    let since = query_value(&query, "since")
        .and_then(crate::plugin_jobs::parse_iso)
        .map(crate::plugin_jobs::fmt_iso);
    let scope = operational_company_ids(&actor);
    let rows = state
        .store
        .list_plugin_logs(row.id, level, since.as_deref(), limit, scope.as_deref())
        .await?;
    let out: Vec<Value> = rows.iter().map(plugin_log_record).collect();
    Ok(Json(out).into_response())
}

/// GET /plugins/:pluginId/jobs/:jobId/runs (plugins.ts:2681-2710):
/// board-org -> plugin 404 -> job 404 -> limit 400 -> rows.
async fn list_job_runs_route(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
    Path((plugin_id, job_id)): Path<(String, String)>,
    Query(query): Query<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    gate!(board_org_gate(&state, &actor, &uri));
    let Some(row) = resolve(&state, &plugin_id).await? else {
        return Ok(plugin_not_found());
    };
    let parsed_job = Uuid::parse_str(&job_id).ok();
    let job = match parsed_job {
        Some(id) => state.store.get_job_by_id_for_plugin(row.id, id).await?,
        None => None,
    };
    let Some(job) = job else {
        return Ok((
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Job not found" })),
        )
            .into_response());
    };
    let limit = match query_value(&query, "limit") {
        None => 25,
        Some(raw) => match raw.parse::<i64>() {
            Ok(n) if (1..=500).contains(&n) => n,
            _ => {
                return Ok(bad_request(
                    "limit must be a number between 1 and 500".to_owned(),
                ));
            }
        },
    };
    let scope = operational_company_ids(&actor);
    let runs = state
        .store
        .list_plugin_job_runs_by_job(job.id, limit, scope.as_deref())
        .await?;
    let out: Vec<Value> = runs.iter().map(plugin_job_run_record).collect();
    Ok(Json(out).into_response())
}

/// POST /plugins/:pluginId/jobs/:jobId/trigger
/// (plugins.ts:2732-2758): instance-admin gate (before any
/// store call) -> plugin 404 -> job 404 -> dispatch; any
/// scheduler failure -> 400 with the TS message.
async fn trigger_job_route(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
    Path((plugin_id, job_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    gate!(instance_admin_gate(&state, &actor, &uri));
    let Some(row) = resolve(&state, &plugin_id).await? else {
        return Ok(plugin_not_found());
    };
    let parsed_job = Uuid::parse_str(&job_id).ok();
    let job = match parsed_job {
        Some(id) => state.store.get_job_by_id_for_plugin(row.id, id).await?,
        None => None,
    };
    let Some(job) = job else {
        return Ok((
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Job not found" })),
        )
            .into_response());
    };
    match state.plugin_jobs.trigger_job(&state.plugins, job.id).await {
        Ok(triggered) => Ok(Json(json!({
            "runId": triggered.run_id,
            "jobId": triggered.job_id,
        }))
        .into_response()),
        Err(message) => Ok(bad_request(message)),
    }
}

/// TS `pluginWebhookJsonbValue` (plugins.ts:490-497) value-level
/// port: U+0000 dropped from strings (recursively). Lone
/// surrogates cannot exist in Rust strings; paired escapes
/// already decoded by the JSON parser (TS parity).
fn webhook_jsonb_value(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(text.chars().filter(|c| *c != '\0').collect()),
        Value::Array(items) => Value::Array(items.iter().map(webhook_jsonb_value).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), webhook_jsonb_value(item)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn rpc_error_message(err: &crate::plugin_worker::PluginError) -> String {
    match err {
        crate::plugin_worker::PluginError::Rpc { message, .. } => message.clone(),
        other => other.to_string(),
    }
}

/// POST /plugins/:pluginId/webhooks/:endpointKey
/// (plugins.ts:2800-2918): NO gate. 404 plugin -> 400 not
/// ready -> 400 manifest missing -> 400 capability -> 404
/// undeclared endpoint -> insert pending -> handleWebhook ->
/// 200 success / 502 failed.
async fn webhook_route(
    State(state): State<AppState>,
    Path((plugin_id, endpoint_key)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let Some(row) = resolve(&state, &plugin_id).await? else {
        return Ok(plugin_not_found());
    };
    if row.status != "ready" {
        return Ok(bad_request(format!(
            "Plugin is not ready (current status: {})",
            row.status
        )));
    }
    let manifest = json_text(&row.manifest_json);
    if manifest.is_null() {
        return Ok(bad_request("Plugin manifest is missing".to_owned()));
    }
    let capabilities: Vec<String> = manifest
        .get("capabilities")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if !capabilities.iter().any(|cap| cap == "webhooks.receive") {
        return Ok(bad_request(
            "Plugin does not have the webhooks.receive capability".to_owned(),
        ));
    }
    let declared = manifest.get("webhooks").and_then(Value::as_array);
    let is_declared = declared.is_some_and(|items| {
        items.iter().any(|item| {
            item.get("endpointKey").and_then(Value::as_str) == Some(endpoint_key.as_str())
        })
    });
    if !is_declared {
        return Ok((
            StatusCode::NOT_FOUND,
            Json(json!({
                "error": format!("Webhook endpoint '{endpoint_key}' is not declared by this plugin")
            })),
        )
            .into_response());
    }
    // Stored headers: multi-values joined ", " (U2 resolved
    // from plugins.ts:2841-2848); RPC forwards string|string[].
    let mut stored_headers = serde_json::Map::new();
    let mut rpc_headers = serde_json::Map::new();
    for (name, value) in headers.iter() {
        let key = name.as_str().to_owned();
        let joined = value.to_str().unwrap_or_default().to_owned();
        let existing = rpc_headers.get_mut(&key);
        match existing {
            None => {
                stored_headers.insert(key.clone(), json!(joined.clone()));
                rpc_headers.insert(key, json!(joined));
            }
            Some(Value::String(first)) => {
                let first = first.clone();
                stored_headers.insert(key.clone(), json!(format!("{first}, {joined}")));
                *existing.unwrap() = json!([first, joined]);
            }
            Some(Value::Array(items)) => {
                items.push(json!(joined));
                if let Some(Value::String(stored)) = stored_headers.get_mut(&key) {
                    *stored = format!(
                        "{stored}, {}",
                        items.last().and_then(Value::as_str).unwrap_or_default()
                    );
                }
            }
            Some(_) => {}
        }
    }
    let raw_body = String::from_utf8_lossy(&body).into_owned();
    let parsed_body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let payload = webhook_jsonb_value(&parsed_body);
    let stored = webhook_jsonb_value(&Value::Object(stored_headers));
    let request_id = Uuid::new_v4().to_string();
    let started_at = time::OffsetDateTime::now_utc();
    let delivery = state
        .store
        .create_plugin_webhook_delivery(
            row.id,
            None,
            &endpoint_key,
            None,
            &payload.to_string(),
            &stored.to_string(),
            &crate::plugin_jobs::fmt_iso(started_at),
        )
        .await?;
    let params = json!({
        "endpointKey": endpoint_key,
        "headers": Value::Object(rpc_headers),
        "rawBody": raw_body,
        "parsedBody": parsed_body,
        "requestId": request_id,
    });
    let call_started = std::time::Instant::now();
    match state
        .plugins
        .call(&row.plugin_key, None, "handleWebhook", params, None)
        .await
    {
        Ok(_) => {
            let duration_ms = call_started.elapsed().as_millis() as i64;
            state
                .store
                .complete_plugin_webhook_delivery(delivery.id, "success", None, Some(duration_ms))
                .await?;
            Ok(Json(json!({ "deliveryId": delivery.id, "status": "success" })).into_response())
        }
        Err(err) => {
            let message = rpc_error_message(&err);
            let duration_ms = call_started.elapsed().as_millis() as i64;
            state
                .store
                .complete_plugin_webhook_delivery(
                    delivery.id,
                    "failed",
                    Some(&message),
                    Some(duration_ms),
                )
                .await?;
            Ok((
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "deliveryId": delivery.id,
                    "status": "failed",
                    "error": message,
                })),
            )
                .into_response())
        }
    }
}

/// GET /plugins/:pluginId/dashboard (plugins.ts:3086-3262):
/// board-org -> 404 -> never-501 sections degrading to
/// `[]`/`null`; runs enriched with jobKey, deliveries trimmed.
async fn dashboard_route(
    State(state): State<AppState>,
    actor: Actor,
    uri: Uri,
    Path(plugin_id): Path<String>,
) -> Result<Response, ApiError> {
    gate!(board_org_gate(&state, &actor, &uri));
    let Some(row) = resolve(&state, &plugin_id).await? else {
        return Ok(plugin_not_found());
    };
    let scope = operational_company_ids(&actor);
    let worker = state.plugins.diagnostics(&row.plugin_key).await;
    let recent_job_runs: Vec<Value> = match state
        .store
        .list_plugin_job_runs_by_plugin(row.id, None, 10, scope.as_deref())
        .await
    {
        Ok(runs) => {
            let job_key_map: std::collections::HashMap<Uuid, String> = state
                .store
                .list_jobs(row.id, None)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|job| (job.id, job.job_key))
                .collect();
            runs.iter()
                .map(|run| {
                    let mut record = json!({
                        "id": run.id,
                        "jobId": run.job_id,
                        "trigger": run.trigger,
                        "status": run.status,
                        "durationMs": run.duration_ms,
                        "error": run.error,
                        "startedAt": run.started_at,
                        "finishedAt": run.finished_at,
                        "createdAt": run.created_at,
                    });
                    if let Some(job_key) = job_key_map.get(&run.job_id) {
                        record["jobKey"] = json!(job_key);
                    }
                    record
                })
                .collect()
        }
        Err(_) => Vec::new(),
    };
    let recent_webhook_deliveries: Vec<Value> = match state
        .store
        .list_plugin_webhook_deliveries_by_plugin(row.id, 10, scope.as_deref())
        .await
    {
        Ok(deliveries) => deliveries
            .iter()
            .map(|delivery| {
                json!({
                    "id": delivery.id,
                    "webhookKey": delivery.webhook_key,
                    "status": delivery.status,
                    "durationMs": delivery.duration_ms,
                    "error": delivery.error,
                    "startedAt": delivery.started_at,
                    "finishedAt": delivery.finished_at,
                    "createdAt": delivery.created_at,
                })
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    Ok(Json(json!({
        "pluginId": row.id,
        "worker": worker,
        "recentJobRuns": recent_job_runs,
        "recentWebhookDeliveries": recent_webhook_deliveries,
        "health": plugin_health_body(&row),
        "checkedAt": crate::plugin_jobs::fmt_iso(time::OffsetDateTime::now_utc()),
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use paperclip_db::{NewPlugin, Store};
    use std::net::{IpAddr, SocketAddr};
    use std::sync::Mutex;

    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    /// Serializes env-touching tests (cloud floors / examples root).
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        local_config_with(None)
    }

    fn local_config_with(hidden: Option<&str>) -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-plugin-registry-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let hidden = hidden.map(str::to_owned);
        crate::config::Config::from_getter(move |key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            "PAPERCLIP_HIDDEN_SETTINGS" => hidden.clone(),
            _ => None,
        })
        .expect("local config")
    }

    async fn local_router() -> (Router, AppState) {
        local_router_with(local_config()).await
    }

    async fn local_router_with(config: crate::config::Config) -> (Router, AppState) {
        let store = Store::connect_memory().await.expect("memory store");
        let state = AppState::new(store, config);
        let router = Router::new().merge(routes()).with_state(state.clone());
        (router, state)
    }

    async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn request(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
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
        req.extensions_mut().insert(ConnectInfo(peer(1)));
        req
    }

    async fn seed_plugin(state: &AppState, key: &str, status: &str, manifest: &str) -> PluginRow {
        let row = state
            .store
            .install_plugin(&NewPlugin {
                plugin_key: key.to_owned(),
                package_name: format!("@paperclipai/plugin-{key}"),
                version: "1.0.0".to_owned(),
                api_version: 1,
                categories_json: "[]".to_owned(),
                manifest_json: manifest.to_owned(),
                package_path: None,
            })
            .await
            .expect("seed plugin");
        if status != "installed" {
            state
                .store
                .update_plugin_status(row.id, status, None)
                .await
                .expect("set status")
                .expect("row");
        }
        state
            .store
            .get_plugin_by_id(row.id)
            .await
            .expect("reread")
            .expect("row")
    }

    fn session_board(user_id: Uuid, memberships: Vec<Uuid>, admin: bool) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: admin,
            memberships,
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn agent_actor() -> Actor {
        Actor::Agent {
            agent_id: Uuid::now_v7(),
            company_id: Uuid::now_v7(),
            responsible_user_id: String::new(),
            run_id: None,
            relayed_human_user_id: None,
        }
    }

    async fn response_json(resp: Response) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn list_status_validation_and_installed_filter() {
        let (router, state) = local_router().await;
        let a = seed_plugin(&state, "a-key", "installed", "{}").await;
        let b = seed_plugin(&state, "b-key", "ready", "{}").await;
        let c = seed_plugin(&state, "c-key", "installed", "{}").await;
        state
            .store
            .uninstall_plugin(c.id, false)
            .await
            .expect("soft uninstall");
        let (status, body) = send(router.clone(), request(Method::GET, "/api/plugins", None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let keys: Vec<&str> = body
            .as_array()
            .expect("array")
            .iter()
            .map(|row| row["pluginKey"].as_str().expect("key"))
            .collect();
        assert_eq!(keys, vec!["a-key", "b-key"], "uninstalled excluded: {body}");
        let (status, body) = send(
            router.clone(),
            request(Method::GET, "/api/plugins?status=ready", None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body[0]["id"], json!(b.id));
        let (status, body) = send(
            router.clone(),
            request(Method::GET, "/api/plugins?statusInstalled", None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unrelated keys ignored: {body}");
        let (status, body) = send(
            router.clone(),
            request(Method::GET, "/api/plugins?status=bogus", None),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            json!(
                "Invalid status 'bogus'. Must be one of: installed, ready, disabled, error, upgrade_pending, uninstalled"
            )
        );
        let (status, body) = send(
            router.clone(),
            request(Method::GET, "/api/plugins?status=uninstalled", None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body[0]["pluginKey"], json!("c-key"));
        let _ = a;
    }

    #[tokio::test]
    async fn get_by_uuid_and_key_and_health_shape() {
        let (router, state) = local_router().await;
        let row = seed_plugin(&state, "demo-key", "ready", "{\"id\":\"demo-key\"}").await;
        for reference in [row.id.to_string(), "demo-key".to_owned()] {
            let uri = format!("/api/plugins/{reference}");
            let (status, body) = send(router.clone(), request(Method::GET, &uri, None)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["pluginKey"], json!("demo-key"));
            assert_eq!(body["supportsConfigTest"], json!(false));
        }
        let (status, body) = send(
            router.clone(),
            request(Method::GET, "/api/plugins/nope", None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Plugin not found"));
        // Healthy ready row.
        let uri = format!("/api/plugins/{}/health", row.id);
        let (status, body) = send(router.clone(), request(Method::GET, &uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["healthy"], json!(true));
        assert_eq!(body["checks"].as_array().expect("checks").len(), 3);
        assert!(
            body.get("lastError").is_none(),
            "lastError omitted when null: {body}"
        );
        // Unhealthy installed row with error + invalid manifest.
        let sick = seed_plugin(&state, "sick-key", "installed", "{}").await;
        state
            .store
            .update_plugin_status(sick.id, "installed", Some("boom"))
            .await
            .expect("set error");
        let uri = format!("/api/plugins/{}/health", sick.id);
        let (status, body) = send(router.clone(), request(Method::GET, &uri, None)).await;
        assert_eq!(status, StatusCode::OK, "200 even unhealthy: {body}");
        assert_eq!(body["healthy"], json!(false));
        assert_eq!(body["lastError"], json!("boom"));
        let checks = body["checks"].as_array().expect("checks");
        assert_eq!(checks.len(), 4);
        assert_eq!(checks[3]["name"], json!("error_state"));
        assert_eq!(checks[1]["passed"], json!(false), "manifest invalid");
    }

    #[tokio::test]
    async fn gate_denials_envelopes() {
        let (_router, state) = local_router().await;
        // Agent read denial: coded envelope + remediation.
        let resp = list_plugins(
            State(state.clone()),
            agent_actor(),
            Uri::from_static("/api/plugins"),
            Query(vec![]),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], json!("board_access_required"));
        assert_eq!(body["error"], json!("Board access required"));
        let remediation = body["remediation"].as_str().expect("remediation");
        assert!(
            remediation.contains("Plugin management is board-only throughout"),
            "{remediation}"
        );
        assert!(
            remediation.contains("[Open plugin settings]"),
            "{remediation}"
        );
        assert!(
            remediation.contains("this denial is final"),
            "{remediation}"
        );
        // Board without memberships -> org denial.
        let outsider = session_board(Uuid::now_v7(), vec![], false);
        let resp = list_plugins(
            State(state.clone()),
            outsider,
            Uri::from_static("/api/plugins"),
            Query(vec![]),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            json!("Company membership or instance admin access required")
        );
        // Anon -> house 401.
        let resp = list_plugins(
            State(state.clone()),
            Actor::None,
            Uri::from_static("/api/plugins"),
            Query(vec![]),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], json!("authentication required"));
        // Write gate: session board non-admin -> instance admin required.
        let member = session_board(Uuid::now_v7(), vec![Uuid::now_v7()], false);
        let resp = enable_plugin(
            State(state.clone()),
            member,
            Uri::from_static("/api/plugins/x/enable"),
            Path("x".to_owned()),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], json!("Instance admin access required"));
    }

    #[tokio::test]
    async fn ui_contributions_ready_only() {
        let (router, state) = local_router().await;
        let manifest = json!({
            "id": "ui-key",
            "displayName": "UI Demo",
            "ui": { "slots": [{ "slot": "settings" }], "launchers": [{ "id": "ui-launcher" }] },
            "launchers": [{ "id": "legacy-launcher" }],
        })
        .to_string();
        let ready = seed_plugin(&state, "ui-key", "ready", &manifest).await;
        let _installed = seed_plugin(&state, "off-key", "installed", &manifest).await;
        let _bare = seed_plugin(&state, "bare-key", "ready", "{}").await;
        let (status, body) = send(
            router.clone(),
            request(Method::GET, "/api/plugins/ui-contributions", None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let arr = body.as_array().expect("array");
        assert_eq!(arr.len(), 1, "ready+ui only: {body}");
        assert_eq!(arr[0]["pluginId"], json!(ready.id));
        assert_eq!(arr[0]["displayName"], json!("UI Demo"));
        assert_eq!(arr[0]["uiEntryFile"], json!("index.js"));
        assert_eq!(arr[0]["slots"].as_array().expect("slots").len(), 1);
        assert_eq!(
            arr[0]["launchers"].as_array().expect("launchers").len(),
            2,
            "legacy + ui launchers concatenated: {body}"
        );
    }

    #[tokio::test]
    // ENV_LOCK is deliberately held across awaits: it serializes
    // process-env mutation between these tests.
    #[allow(clippy::await_holding_lock)]
    async fn examples_scan_tempdir() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let root = std::env::temp_dir().join(format!(
            "paperclip-examples-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let demo = root.join("demo-one");
        std::fs::create_dir_all(demo.join("src")).expect("demo src");
        std::fs::create_dir_all(demo.join("dist")).expect("demo dist");
        std::fs::write(demo.join("dist/index.js"), "// built").expect("dist entry");
        std::fs::write(
            demo.join("src/manifest.ts"),
            "export const PLUGIN_ID = \"demo.one\";\nexport const manifest = { displayName: \"Demo One\", description: \"A demo\" };\n",
        )
        .expect("manifest source");
        std::fs::write(
            demo.join("package.json"),
            json!({
                "name": "plugin-demo-one",
                "paperclipPlugin": { "manifest": "./dist/manifest.js" },
            })
            .to_string(),
        )
        .expect("demo package.json");
        let sandbox = root.join("examples").join("sandbox-thing");
        std::fs::create_dir_all(&sandbox).expect("sandbox dir");
        std::fs::write(
            sandbox.join("package.json"),
            json!({
                "name": "@paperclipai/plugin-sandbox-thing",
                "paperclipPlugin": {},
            })
            .to_string(),
        )
        .expect("sandbox package.json");
        let skipped = root.join("node_modules").join("junk");
        std::fs::create_dir_all(&skipped).expect("junk dir");
        std::fs::write(
            skipped.join("package.json"),
            json!({ "name": "junk", "paperclipPlugin": {} }).to_string(),
        )
        .expect("junk package.json");
        let (router, _state) = local_router().await;
        // SAFETY: serialized by ENV_LOCK; readers use atomic C env calls.
        unsafe {
            std::env::set_var("PAPERCLIP_EXAMPLES_ROOT", &root);
        }
        let (status, body) = send(
            router.clone(),
            request(Method::GET, "/api/plugins/examples", None),
        )
        .await;
        // SAFETY: serialized by ENV_LOCK; readers use atomic C env calls.
        unsafe {
            std::env::remove_var("PAPERCLIP_EXAMPLES_ROOT");
        }
        assert_eq!(status, StatusCode::OK, "{body}");
        let arr = body.as_array().expect("array");
        assert_eq!(arr.len(), 2, "node_modules skipped: {body}");
        assert_eq!(
            arr[0]["tag"],
            json!("first-party"),
            "first-party first: {body}"
        );
        assert_eq!(arr[0]["pluginKey"], json!("demo.one"));
        assert_eq!(arr[0]["displayName"], json!("Demo One"));
        assert_eq!(arr[0]["description"], json!("A demo"));
        assert_eq!(arr[0]["hasBuiltEntrypoints"], json!(true));
        assert_eq!(arr[0]["experimental"], json!(false));
        assert_eq!(arr[1]["tag"], json!("example"));
        assert_eq!(arr[1]["experimental"], json!(true), "sandbox name");
        assert_eq!(
            arr[1]["pluginKey"],
            json!("@paperclipai/plugin-sandbox-thing")
        );
        assert_eq!(arr[1]["displayName"], json!("Sandbox Thing"));
        assert_eq!(arr[1]["hasBuiltEntrypoints"], json!(false));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    // ENV_LOCK is deliberately held across awaits: it serializes
    // process-env mutation between these tests.
    #[allow(clippy::await_holding_lock)]
    async fn install_validation_order_and_loud_defer() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        // SAFETY: serialized by ENV_LOCK; readers use atomic C env calls.
        unsafe {
            std::env::remove_var("PAPERCLIP_CLOUD_TENANT_SERVER_TOKEN");
        }
        // SAFETY: serialized by ENV_LOCK; readers use atomic C env calls.
        unsafe {
            std::env::remove_var("PAPERCLIP_MANAGED_CONFIG");
        }
        let (router, state) = local_router().await;
        let post = |body: Value| {
            let router = router.clone();
            async move {
                send(
                    router,
                    request(Method::POST, "/api/plugins/install", Some(body)),
                )
                .await
            }
        };
        let cases: Vec<(Value, &str)> = vec![
            (json!({}), "packageName is required and must be a string"),
            (
                json!({ "packageName": 5 }),
                "packageName is required and must be a string",
            ),
            (
                json!({ "packageName": "x", "version": 5 }),
                "version must be a string if provided",
            ),
            (
                json!({ "packageName": "x", "isLocalPath": "yes" }),
                "isLocalPath must be a boolean if provided",
            ),
            (
                json!({ "packageName": "  " }),
                "packageName cannot be empty",
            ),
            (
                json!({ "packageName": "a<b" }),
                "packageName contains invalid characters",
            ),
        ];
        for (body, expected) in cases {
            let (status, resp) = post(body.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body} -> {resp}");
            assert_eq!(resp["error"], json!(expected), "{body}");
        }
        // Local path that does not exist -> canonicalize reason.
        let (status, resp) = post(json!({
            "packageName": "/nope/missing-plugin-dir",
            "isLocalPath": true,
        }))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
        assert_eq!(
            resp["error"],
            json!("Invalid localPath: path does not exist: /nope/missing-plugin-dir")
        );
        // Valid npm-shaped name passes validation, then defers loudly.
        let (status, resp) = post(json!({ "packageName": "@scope/plugin-x" })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
        assert_eq!(
            resp["error"],
            json!("Plugin installation is not available in this build")
        );
        // Valid local dir also defers after canonicalization.
        let dir = std::env::temp_dir().join(format!("paperclip-install-ok-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("install dir");
        let (status, resp) = post(json!({
            "packageName": dir.to_string_lossy(),
            "isLocalPath": true,
        }))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
        assert_eq!(
            resp["error"],
            json!("Plugin installation is not available in this build")
        );
        // Nothing was inserted by any deferred install.
        let rows = state.store.list_plugins(None).await.expect("list");
        assert!(rows.is_empty(), "deferred install inserts nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    // ENV_LOCK is deliberately held across awaits: it serializes
    // process-env mutation between these tests.
    #[allow(clippy::await_holding_lock)]
    async fn cloud_floors_block_npm_and_foreign_local() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let (router, state) = local_router().await;
        // SAFETY: serialized by ENV_LOCK; readers use atomic C env calls.
        unsafe {
            std::env::set_var("PAPERCLIP_CLOUD_TENANT_SERVER_TOKEN", "tok");
        }
        let (status, resp) = send(
            router.clone(),
            request(
                Method::POST,
                "/api/plugins/install",
                Some(json!({ "packageName": "@scope/plugin-x" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{resp}");
        assert_eq!(
            resp["error"],
            json!(
                "npm installs are disabled on cloud-managed instances; only plugins bundled with the application may be installed"
            )
        );
        // Local path outside the bundled root -> catalog floor.
        let dir = std::env::temp_dir().join(format!("paperclip-cloud-local-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("local dir");
        let (status, resp) = send(
            router.clone(),
            request(
                Method::POST,
                "/api/plugins/install",
                Some(json!({
                    "packageName": dir.to_string_lossy(),
                    "isLocalPath": true,
                })),
            ),
        )
        .await;
        // SAFETY: serialized by ENV_LOCK; readers use atomic C env calls.
        unsafe {
            std::env::remove_var("PAPERCLIP_CLOUD_TENANT_SERVER_TOKEN");
        }
        assert_eq!(status, StatusCode::FORBIDDEN, "{resp}");
        assert_eq!(
            resp["error"],
            json!(
                "cloud-managed instances may only install plugins from the bundled plugin catalog"
            )
        );
        let _ = state;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn hidden_settings_gate_blocks_writes() {
        let (_router, state) = local_router_with(local_config_with(Some("instance.plugins"))).await;
        let admin = session_board(Uuid::now_v7(), vec![], true);
        let resp = enable_plugin(
            State(state),
            admin,
            Uri::from_static("/api/plugins/x/enable"),
            Path("x".to_owned()),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], json!("settings_operator_managed"));
        assert_eq!(
            body["error"],
            json!("Plugin management is managed by the hosting operator on this instance")
        );
    }

    #[tokio::test]
    async fn lifecycle_flow_guards_and_audit() {
        let (router, state) = local_router().await;
        let cid = state
            .store
            .create_company("Company LF", "LF")
            .await
            .expect("company")
            .id;
        let row = seed_plugin(&state, "flow-key", "installed", "{}").await;
        let base = format!("/api/plugins/{}", row.id);
        let post = |suffix: &str, body: Option<Value>| {
            let router = router.clone();
            let uri = format!("{base}{suffix}");
            async move { send(router, request(Method::POST, &uri, body)).await }
        };
        // Enable from installed -> guard 400 verbatim.
        let (status, body) = post("/enable", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            json!(
                "Cannot enable plugin in status 'installed'. Plugin must be in 'disabled', 'error', or 'upgrade_pending' status to be enabled."
            )
        );
        // Move to ready (store-level), then disable with reason.
        state
            .store
            .update_plugin_status(row.id, "ready", None)
            .await
            .expect("ready");
        let (status, body) = post("/disable", Some(json!({ "reason": "maint window" }))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], json!("disabled"));
        assert_eq!(body["lastError"], json!("maint window"));
        // Upgrade from disabled -> guard.
        let (status, body) = post("/upgrade", Some(json!({ "version": "9.9.9" }))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            json!(
                "Cannot upgrade plugin in status 'disabled'. Plugin must be in 'ready' or 'upgrade_pending' status to be upgraded."
            )
        );
        // Enable -> ready, lastError cleared.
        let (status, body) = post("/enable", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], json!("ready"));
        assert_eq!(body["lastError"], Value::Null);
        // Upgrade on ready: unchanged record (no fetch in W3-36).
        let (status, body) = post("/upgrade", Some(json!({ "version": "9.9.9" }))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["version"], json!("1.0.0"));
        assert_eq!(body["status"], json!("ready"));
        // Disable without reason body.
        let (status, body) = post("/disable", Some(json!({}))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], json!("disabled"));
        // Soft delete, already-uninstalled guard, purge, then 404.
        let (status, body) = send(router.clone(), request(Method::DELETE, &base, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], json!("uninstalled"));
        let (status, body) = send(router.clone(), request(Method::DELETE, &base, None)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            json!(
                "Plugin flow-key is already uninstalled. Use removeData=true to permanently delete it."
            )
        );
        let (status, body) = send(
            router.clone(),
            request(Method::DELETE, &format!("{base}?purge=true"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = send(router.clone(), request(Method::GET, &base, None)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        // Audit fan-out landed in the sole company.
        for action in [
            "plugin.disabled",
            "plugin.enabled",
            "plugin.upgraded",
            "plugin.uninstalled",
        ] {
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM activity_log WHERE company_id = ? AND action = ? AND entity_id = ?",
            )
            .bind(cid.to_string())
            .bind(action)
            .bind(row.id.to_string())
            .fetch_one(state.store.pool())
            .await
            .expect("audit count");
            assert!(count >= 1, "audit {action} count {count}");
        }
    }

    /// W3-37 lane: config GET/POST/test gates + schema rejection,
    /// bridge data/action gates and scope overwrite, SSE 501.
    #[tokio::test]
    async fn config_bridge_and_stream_lane() {
        let (_router, mut state) = local_router().await;
        let company = state
            .store
            .create_company("CfgCo", "CFG")
            .await
            .expect("company");
        let cid = company.id;
        let other = state
            .store
            .create_company("OtherCo", "OTH")
            .await
            .expect("other company");
        // Fake worker echoing bridge methods; key "boom" -> -32004.
        let dir = std::env::temp_dir().join(format!(
            "paperclip-cfg-bridge-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let root = dir.join("acme.cfg");
        std::fs::create_dir_all(&root).expect("plugin root");
        let script = root.join("worker.py");
        std::fs::write(
            &script,
            r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    if "method" not in msg:
        continue
    m = msg.get("method"); mid = msg.get("id")
    if m == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"ok": True, "supportedMethods": ["initialize", "health", "shutdown", "configChanged", "getData", "performAction", "validateConfig"]}}), flush=True)
    elif m in ("getData", "performAction"):
        params = msg.get("params", {}) or {}
        if params.get("key") == "boom":
            print(json.dumps({"jsonrpc": "2.0", "id": mid, "error": {"code": -32004, "message": "no such method"}}), flush=True)
        else:
            print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"echoMethod": m, "params": params}}), flush=True)
    elif m == "validateConfig":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}}), flush=True)
    elif m == "shutdown":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}}), flush=True)
        break
    else:
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}}), flush=True)
"#,
        )
        .expect("worker script");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        let manifest = json!({
            "id": "acme.cfg",
            "apiVersion": 1,
            "capabilities": [],
            "entrypoints": { "worker": "worker.py" },
            "apiRoutes": true,
            "instanceConfigSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "apiKey": { "format": "secret-ref" },
                    "retries": { "type": "integer" }
                }
            }
        });
        std::fs::write(
            root.join("manifest.json"),
            serde_json::to_string(&manifest).expect("manifest json"),
        )
        .expect("manifest file");
        state.plugins = std::sync::Arc::new(crate::plugin_worker::PluginManager::new_with_store(
            Some(dir.clone()),
            Some(state.store.clone()),
        ));
        let row = seed_plugin(&state, "acme.cfg", "ready", &manifest.to_string()).await;
        let secret_id = state
            .store
            .create_secret(cid, "api-key", "company", "cipher", Some("user-1"))
            .await
            .expect("secret");
        let admin = session_board(Uuid::now_v7(), vec![], true);
        let member = session_board(Uuid::now_v7(), vec![cid], false);
        let agent = agent_actor();
        let uri = Uri::from_static("/api/plugins/acme.cfg/config");

        // --- GET gates
        let resp = get_plugin_config(
            State(state.clone()),
            agent.clone(),
            uri.clone(),
            Path("acme.cfg".to_string()),
            Query(vec![("companyId".into(), cid.to_string())]),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let resp = get_plugin_config(
            State(state.clone()),
            member.clone(),
            uri.clone(),
            Path("acme.cfg".to_string()),
            Query(vec![]),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            json!("\"companyId\" is required and must be a non-empty string")
        );
        let resp = get_plugin_config(
            State(state.clone()),
            member.clone(),
            uri.clone(),
            Path("acme.cfg".to_string()),
            Query(vec![("companyId".into(), other.id.to_string())]),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            json!("User does not have access to this company")
        );

        // --- POST save gates + schema + happy path
        let resp = save_plugin_config(
            State(state.clone()),
            member.clone(),
            uri.clone(),
            Path("acme.cfg".to_string()),
            Json(json!({ "companyId": cid.to_string(), "configJson": {} })),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let resp = save_plugin_config(
            State(state.clone()),
            admin.clone(),
            uri.clone(),
            Path("acme.cfg".to_string()),
            Json(json!({ "companyId": cid.to_string(), "configJson": { "retries": "x" } })),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            json!("Configuration does not match the plugin's instanceConfigSchema")
        );
        assert_eq!(body["fieldErrors"][0]["field"], json!("/retries"), "{body}");
        assert_eq!(
            body["fieldErrors"][0]["message"],
            json!("must be integer"),
            "{body}"
        );
        let resp = save_plugin_config(
            State(state.clone()),
            admin.clone(),
            uri.clone(),
            Path("acme.cfg".to_string()),
            Json(json!({
                "companyId": cid.to_string(),
                "configJson": { "apiKey": { "type": "secret_ref", "secretId": secret_id.to_string() } }
            })),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["pluginId"], json!(row.id.to_string()), "{body}");
        assert_eq!(body["companyId"], json!(cid.to_string()), "{body}");
        assert_eq!(body["lastError"], Value::Null, "{body}");
        let resp = get_plugin_config(
            State(state.clone()),
            member.clone(),
            uri.clone(),
            Path("acme.cfg".to_string()),
            Query(vec![("companyId".into(), cid.to_string())]),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["configJson"]["apiKey"]["secretId"],
            json!(secret_id.to_string()),
            "{body}"
        );

        // --- POST test: 502 before start, 200 valid after instance start
        let resp = test_plugin_config(
            State(state.clone()),
            member.clone(),
            uri.clone(),
            Path("acme.cfg".to_string()),
            Json(json!({ "companyId": cid.to_string(), "configJson": {} })),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        state
            .plugins
            .start("acme.cfg")
            .await
            .expect("instance start");
        state
            .plugins
            .start_for_company("acme.cfg", cid)
            .await
            .expect("company start");
        let resp = test_plugin_config(
            State(state.clone()),
            member.clone(),
            uri.clone(),
            Path("acme.cfg".to_string()),
            Json(json!({ "companyId": cid.to_string(), "configJson": {} })),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["valid"], json!(true), "{body}");

        // --- Bridge data: instance scope denied for non-admin;
        // -32004 -> 502 UNKNOWN; scoped echo success.
        let resp = bridge_data(
            State(state.clone()),
            member.clone(),
            uri.clone(),
            Path("acme.cfg".to_string()),
            Json(json!({ "key": "dash", "params": {} })),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let resp = bridge_data(
            State(state.clone()),
            admin.clone(),
            uri.clone(),
            Path("acme.cfg".to_string()),
            Json(json!({ "key": "boom", "companyId": cid.to_string(), "params": {} })),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert_eq!(body["code"], json!("UNKNOWN"), "{body}");
        let resp = bridge_data(
            State(state.clone()),
            admin.clone(),
            uri.clone(),
            Path("acme.cfg".to_string()),
            Json(json!({
                "key": "dash",
                "companyId": cid.to_string(),
                "params": { "companyId": other.id.to_string(), "q": 1 }
            })),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["echoMethod"], json!("getData"), "{body}");
        assert_eq!(
            body["data"]["params"]["companyId"],
            json!(cid.to_string()),
            "spoofed params.companyId overwritten: {body}"
        );

        // --- Bridge action: agent scoped to its own company,
        // params.companyId spoof overwritten.
        let scoped_agent = Actor::Agent {
            agent_id: Uuid::now_v7(),
            company_id: cid,
            responsible_user_id: "user-1".to_string(),
            run_id: None,
            relayed_human_user_id: None,
        };
        // Agent without companyId: instance scope requires an
        // instance admin (TS assertInstanceAdmin) -> 403.
        let resp = bridge_action(
            State(state.clone()),
            scoped_agent.clone(),
            uri.clone(),
            Path("acme.cfg".to_string()),
            Json(json!({ "key": "act", "params": {} })),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let resp = bridge_action(
            State(state.clone()),
            scoped_agent,
            uri.clone(),
            Path("acme.cfg".to_string()),
            Json(json!({
                "key": "act",
                "companyId": cid.to_string(),
                "params": { "companyId": other.id.to_string(), "x": 2 }
            })),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["echoMethod"], json!("performAction"), "{body}");
        assert_eq!(
            body["data"]["params"]["params"]["companyId"],
            json!(cid.to_string()),
            "spoofed params.companyId overwritten: {body}"
        );
        let resp = bridge_action(
            State(state.clone()),
            Actor::None,
            uri.clone(),
            Path("acme.cfg".to_string()),
            Json(json!({ "key": "act", "params": {} })),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

        // --- SSE parity-501 after board-org gate
        let resp = bridge_stream(
            State(state.clone()),
            agent.clone(),
            uri.clone(),
            Path(("acme.cfg".to_string(), "chan".to_string())),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let resp = bridge_stream(
            State(state.clone()),
            admin.clone(),
            uri.clone(),
            Path(("acme.cfg".to_string(), "chan".to_string())),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
        assert_eq!(body["error"], json!("Plugin stream bridge is not enabled"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// W3-39 lane: logs/runs/trigger/webhook/dashboard gate
    /// order, tenant scope, sanitizer, shapes.
    #[tokio::test]
    async fn operational_lane_logs_runs_trigger_webhook_dashboard() {
        let (_router, mut state) = local_router().await;
        let company = state
            .store
            .create_company("OpsCo", "OPS")
            .await
            .expect("company");
        let cid = company.id;
        let other = state
            .store
            .create_company("OtherCo", "OTH")
            .await
            .expect("other");
        let manifest = json!({
            "id": "acme.ops",
            "apiVersion": 1,
            "capabilities": ["webhooks.receive"],
            "entrypoints": { "worker": "worker.py" },
            "webhooks": [{ "endpointKey": "push" }, { "endpointKey": "boom" }],
            "jobs": [{ "jobKey": "nightly", "schedule": "*/30 * * * *" }]
        });
        let row = seed_plugin(&state, "acme.ops", "ready", &manifest.to_string()).await;
        state
            .store
            .sync_job_declarations(
                row.id,
                &[paperclip_db::PluginJobDeclaration {
                    job_key: "nightly".to_owned(),
                    schedule: Some("*/30 * * * *".to_owned()),
                }],
            )
            .await
            .expect("sync");
        let job = state.store.list_jobs(row.id, None).await.expect("jobs")[0].clone();
        let admin = session_board(Uuid::now_v7(), vec![], true);
        let member = session_board(Uuid::now_v7(), vec![cid], false);
        let agent = agent_actor();
        let uri = Uri::from_static("/api/plugins/acme.ops/logs");
        let q = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };

        // Seed logs: own, other-company, instance.
        for (company_id, level, message) in [
            (Some(cid), "info", "own-line"),
            (Some(other.id), "error", "other-line"),
            (None, "info", "instance-line"),
        ] {
            state
                .store
                .insert_plugin_log(row.id, company_id, level, message, None)
                .await
                .expect("log");
        }
        // Agent gate + missing plugin.
        let resp = list_plugin_logs_route(
            State(state.clone()),
            agent.clone(),
            uri.clone(),
            Path("acme.ops".to_string()),
            Query(q(&[])),
        )
        .await
        .expect("call");
        let (status, _) = response_json(resp).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let resp = list_plugin_logs_route(
            State(state.clone()),
            member.clone(),
            uri.clone(),
            Path("acme.missing".to_string()),
            Query(q(&[])),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // Member sees own only; level + clamp + bad-since.
        let resp = list_plugin_logs_route(
            State(state.clone()),
            member.clone(),
            uri.clone(),
            Path("acme.ops".to_string()),
            Query(q(&[("limit", "0"), ("since", "not-a-date")])),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let messages: Vec<&str> = body
            .as_array()
            .expect("array")
            .iter()
            .map(|r| r["message"].as_str().expect("message"))
            .collect();
        assert_eq!(
            messages,
            vec!["own-line"],
            "limit=0 clamps to default, bad since ignored: {body}"
        );
        let resp = list_plugin_logs_route(
            State(state.clone()),
            admin.clone(),
            uri.clone(),
            Path("acme.ops".to_string()),
            Query(q(&[("limit", "999"), ("level", "error")])),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body.as_array().expect("array").len(),
            1,
            "clamp never 400: {body}"
        );
        assert_eq!(body[0]["companyId"], json!(other.id.to_string()));

        // Runs: job 404 precedes limit 400; then limit 400; then scoped rows.
        let runs_uri = Uri::from_static("/api/plugins/acme.ops/jobs/x/runs");
        let resp = list_job_runs_route(
            State(state.clone()),
            member.clone(),
            runs_uri.clone(),
            Path(("acme.ops".to_string(), Uuid::new_v4().to_string())),
            Query(q(&[("limit", "0")])),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Job not found"));
        let resp = list_job_runs_route(
            State(state.clone()),
            member.clone(),
            runs_uri.clone(),
            Path(("acme.ops".to_string(), job.id.to_string())),
            Query(q(&[("limit", "501")])),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            json!("limit must be a number between 1 and 500")
        );
        let own_run = state
            .store
            .create_plugin_job_run(job.id, row.id, Some(cid), "manual")
            .await
            .expect("own run");
        state
            .store
            .complete_plugin_job_run(own_run.id, "succeeded", None, Some(3))
            .await
            .expect("complete own");
        let instance_run = state
            .store
            .create_plugin_job_run(job.id, row.id, None, "schedule")
            .await
            .expect("instance run");
        state
            .store
            .complete_plugin_job_run(instance_run.id, "failed", Some("seed"), None)
            .await
            .expect("settle instance run");
        let resp = list_job_runs_route(
            State(state.clone()),
            member.clone(),
            runs_uri.clone(),
            Path(("acme.ops".to_string(), job.id.to_string())),
            Query(q(&[])),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body.as_array().expect("array").len(),
            1,
            "member scoped: {body}"
        );
        assert_eq!(body[0]["id"], json!(own_run.id.to_string()));

        // Trigger: non-admin 403 even for unknown job (gate first).
        let trig_uri = Uri::from_static("/api/plugins/acme.ops/jobs/x/trigger");
        let resp = trigger_job_route(
            State(state.clone()),
            member.clone(),
            trig_uri.clone(),
            Path(("acme.ops".to_string(), Uuid::new_v4().to_string())),
        )
        .await
        .expect("call");
        let (status, _) = response_json(resp).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "403 before store");
        let resp = trigger_job_route(
            State(state.clone()),
            admin.clone(),
            trig_uri.clone(),
            Path(("acme.ops".to_string(), Uuid::new_v4().to_string())),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Job not found"));
        // No worker running -> 400 TS message.
        let resp = trigger_job_route(
            State(state.clone()),
            admin.clone(),
            trig_uri.clone(),
            Path(("acme.ops".to_string(), job.id.to_string())),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            json!(format!("Worker for plugin \"{}\" is not running", row.id))
        );

        // Fake worker for trigger success + webhook dispatch.
        let dir = std::env::temp_dir().join(format!(
            "paperclip-ops-lane-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let root = dir.join("acme.ops");
        std::fs::create_dir_all(&root).expect("root");
        let script = root.join("worker.py");
        std::fs::write(
            &script,
            r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    if "method" not in msg:
        continue
    m = msg.get("method"); mid = msg.get("id")
    if m == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"ok": True, "supportedMethods": ["initialize", "health", "shutdown", "runJob", "handleWebhook"]}}), flush=True)
    elif m == "handleWebhook":
        params = msg.get("params", {}) or {}
        if params.get("endpointKey") == "boom":
            print(json.dumps({"jsonrpc": "2.0", "id": mid, "error": {"code": -32001, "message": "webhook boom"}}), flush=True)
        else:
            print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"ok": True, "echo": params}}), flush=True)
    elif m == "shutdown":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}}), flush=True)
        break
    else:
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}}), flush=True)
"#,
        )
        .expect("worker");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        std::fs::write(
            root.join("manifest.json"),
            serde_json::to_string(&manifest).expect("manifest json"),
        )
        .expect("manifest file");
        state.plugins = std::sync::Arc::new(crate::plugin_worker::PluginManager::new_with_store(
            Some(dir.clone()),
            Some(state.store.clone()),
        ));
        state.plugins.start("acme.ops").await.expect("start");
        // Start-sync kept the seeded declaration (disk manifest matches).
        assert_eq!(
            state
                .store
                .list_jobs(row.id, None)
                .await
                .expect("jobs")
                .len(),
            1
        );

        let resp = trigger_job_route(
            State(state.clone()),
            admin.clone(),
            trig_uri.clone(),
            Path(("acme.ops".to_string(), job.id.to_string())),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["jobId"], json!(job.id.to_string()));
        let run_id: Uuid = body["runId"]
            .as_str()
            .expect("runId")
            .parse()
            .expect("uuid");
        for _ in 0..100 {
            let run = state
                .store
                .get_plugin_job_run_by_id(run_id)
                .await
                .expect("run")
                .expect("run");
            if run.status == "succeeded" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let run = state
            .store
            .get_plugin_job_run_by_id(run_id)
            .await
            .expect("run")
            .expect("run");
        assert_eq!(run.status, "succeeded", "{run:?}");

        // Webhook chain: undeclared 404, push success (+NUL sanitised), boom 502.
        let mut headers = HeaderMap::new();
        headers.insert("x-sig", "v1".parse().expect("header"));
        let resp = webhook_route(
            State(state.clone()),
            Path(("acme.ops".to_string(), "nope".to_string())),
            headers.clone(),
            Bytes::from("{}"),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(
            body["error"],
            json!("Webhook endpoint 'nope' is not declared by this plugin")
        );
        let resp = webhook_route(
            State(state.clone()),
            Path(("acme.ops".to_string(), "push".to_string())),
            headers.clone(),
            Bytes::from("{\"note\":\"a\\u0000b\"}"),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], json!("success"));
        let delivery_id: Uuid = body["deliveryId"]
            .as_str()
            .expect("deliveryId")
            .parse()
            .expect("uuid");
        let delivery = state
            .store
            .get_plugin_webhook_delivery_by_id(delivery_id)
            .await
            .expect("delivery")
            .expect("delivery");
        assert_eq!(delivery.status, "success");
        assert_eq!(
            delivery.payload, "{\"note\":\"ab\"}",
            "NUL dropped by sanitizer"
        );
        let resp = webhook_route(
            State(state.clone()),
            Path(("acme.ops".to_string(), "boom".to_string())),
            headers,
            Bytes::from("{}"),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert_eq!(body["status"], json!("failed"));
        assert_eq!(body["error"], json!("webhook boom"));

        // Dashboard: worker diagnostics present, jobKey enrichment,
        // trimmed deliveries (no payload key), health checks.
        let dash_uri = Uri::from_static("/api/plugins/acme.ops/dashboard");
        let resp = dashboard_route(
            State(state.clone()),
            member.clone(),
            dash_uri,
            Path("acme.ops".to_string()),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["pluginId"], json!(row.id.to_string()));
        assert_eq!(body["worker"]["status"], json!("running"), "{body}");
        assert!(body["worker"]["pid"].is_number(), "{body}");
        assert_eq!(body["worker"]["uptime"], Value::Null, "U1: no Rust source");
        let runs = body["recentJobRuns"].as_array().expect("runs");
        assert!(!runs.is_empty());
        assert!(
            runs.iter().all(|r| r["jobKey"] == json!("nightly")),
            "{body}"
        );
        let deliveries = body["recentWebhookDeliveries"]
            .as_array()
            .expect("deliveries");
        assert_eq!(
            deliveries.len(),
            0,
            "member scope excludes NULL-company deliveries: {body}"
        );
        let resp = dashboard_route(
            State(state.clone()),
            admin.clone(),
            Uri::from_static("/api/plugins/acme.ops/dashboard"),
            Path("acme.ops".to_string()),
        )
        .await
        .expect("call");
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["recentWebhookDeliveries"]
                .as_array()
                .expect("deliveries")
                .len(),
            2,
            "instance admin sees NULL-company deliveries: {body}"
        );
        assert!(
            deliveries.iter().all(|d| d.get("payload").is_none()),
            "trimmed: {body}"
        );
        let check_names: Vec<&str> = body["health"]["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .map(|c| c["name"].as_str().expect("name"))
            .collect();
        assert_eq!(check_names, vec!["registry", "manifest", "status"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
