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
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, Uri};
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
    Ok(Json(body).into_response())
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
}
