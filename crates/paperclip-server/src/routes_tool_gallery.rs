//! Tool gallery, preflight, probe, MCP import preview, and
//! connect (W3-08; plan `docs/plans/parity/w3-08-gallery-connect.md`).
//! Static gallery data is embedded from the TS app-definitions
//! JSON catalog (`assets/gallery_apps.json`, 119 definitions);
//! outbound endpoint calls go through the SSRF guard (`ssrf.rs`).

use std::collections::HashSet;
use std::sync::OnceLock;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use paperclip_db::ToolConnectionRow;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::routes_cimd::resolve_base;
use crate::routes_github_oauth::rfc3339_now;
use crate::routes_tool_connections::AI_RECONNECT_ONLY;
use crate::ssrf;

pub(crate) const ORG_GRANT_REASON: &str = "Only a company owner, administrator, or connection manager can share this credential with the organization.";
const COMPANY_INSTALL_REASON: &str =
    "Only someone who can configure this connection can choose this.";
const AGENT_GRANT_REASON: &str =
    "Only connection managers can authorize a dedicated agent identity";
const MEMORY_CONNECTOR_IDS: [&str; 5] = ["mem0", "zep", "supermemory", "cognee", "honcho"];

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{company_id}/tools/gallery",
            get(gallery_handler),
        )
        .route(
            "/api/companies/{company_id}/tools/apps/{gallery_key}/preflight",
            get(preflight_handler),
        )
        .route(
            "/api/companies/{company_id}/tools/apps/probe-mcp",
            post(probe_handler),
        )
        .route(
            "/api/companies/{company_id}/tools/mcp/import-json",
            post(import_json_handler),
        )
        .route(
            "/api/companies/{company_id}/tools/apps/connect",
            post(connect_handler),
        )
}

// ----------------------------------------------------------------
// Static gallery asset + slug sets
// ----------------------------------------------------------------

/// W3-27 reuse: cloned gallery app definitions (119 apps).
pub(crate) fn gallery_apps() -> Vec<Value> {
    gallery_asset()
        .get("apps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn gallery_asset() -> &'static Value {
    static ASSET: OnceLock<Value> = OnceLock::new();
    ASSET.get_or_init(|| {
        serde_json::from_str(include_str!("../assets/gallery_apps.json"))
            .expect("gallery asset parses")
    })
}

pub(crate) fn slug_set(key: &str) -> HashSet<String> {
    gallery_asset()
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn app_slug(app: &Value) -> &str {
    app.get("slug").and_then(Value::as_str).unwrap_or_default()
}

pub(crate) fn find_gallery_app(slug: &str) -> Option<Value> {
    gallery_asset()
        .get("apps")
        .and_then(Value::as_array)
        .and_then(|apps| apps.iter().find(|app| app_slug(app) == slug).cloned())
}

// ----------------------------------------------------------------
// Gates (house bundles; managementGuard capability evaluator is
// not ported — plan D3)
// ----------------------------------------------------------------

pub(crate) fn parse_company(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("Company not found"))
}

pub(crate) struct Membership {
    pub(crate) status: String,
    pub(crate) role: Option<String>,
    pub(crate) user_id: String,
}

pub(crate) async fn board_membership(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> Result<Membership, ApiError> {
    actor.require_board()?;
    actor
        .require_company(company_id)
        .map_err(|_| ApiError::not_found("Company not found"))?;
    let user_id = match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => user_id.to_string(),
        _ => "local-board".to_owned(),
    };
    let value = state
        .store
        .find_membership(company_id, "user", &user_id)
        .await?;
    Ok(match value {
        Some(value) => Membership {
            status: value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            role: value
                .get("membershipRole")
                .and_then(Value::as_str)
                .map(str::to_owned),
            user_id,
        },
        None => Membership {
            status: String::new(),
            role: None,
            user_id,
        },
    })
}

/// Active non-viewer membership (TS `activeToolMembership` minus
/// its local-implicit/instance-admin passes, which house
/// `require_company` already covers structurally).
pub(crate) fn require_active_non_viewer(
    membership: &Membership,
    actor: &Actor,
) -> Result<(), ApiError> {
    if matches!(
        actor,
        Actor::Board {
            instance_admin: true,
            ..
        }
    ) || matches!(
        actor,
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        }
    ) {
        return Ok(());
    }
    if membership.status != "active" {
        return Err(ApiError::forbidden(
            "User does not have active company access",
        ));
    }
    if membership.role.as_deref() == Some("viewer") {
        return Err(ApiError::forbidden("Viewer access is read-only"));
    }
    Ok(())
}

fn is_unrestricted(actor: &Actor) -> bool {
    matches!(
        actor,
        Actor::Board {
            instance_admin: true,
            ..
        }
    ) || matches!(
        actor,
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        }
    )
}

/// TS `isToolConnectionManagerQuiet` over the house substrate:
/// unrestricted → true; inactive/viewer → false; owner/admin
/// role → true; else `tools:manage_connections` (role-derived or
/// explicit company-scoped principal grant).
pub(crate) async fn is_manager_quiet(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    membership: &Membership,
) -> Result<bool, ApiError> {
    if is_unrestricted(actor) {
        return Ok(true);
    }
    if membership.status != "active" || membership.role.as_deref() == Some("viewer") {
        return Ok(false);
    }
    if matches!(membership.role.as_deref(), Some("owner") | Some("admin")) {
        return Ok(true);
    }
    if let Some(role) = membership.role.as_deref()
        && crate::routes_access::grants_for_human_role(role).contains(&"tools:manage_connections")
    {
        return Ok(true);
    }
    let grants = state
        .store
        .list_principal_grants(company_id, "user", &membership.user_id)
        .await?;
    Ok(grants.iter().any(|grant| {
        grant.get("permissionKey").and_then(Value::as_str) == Some("tools:manage_connections")
            && match grant.get("scope") {
                None | Some(Value::Null) => true,
                Some(scope) => match scope.get("companyId").and_then(Value::as_str) {
                    None => true,
                    Some(scoped) => scoped == company_id.to_string(),
                },
            }
    }))
}

// ----------------------------------------------------------------
// Gallery assembly helpers
// ----------------------------------------------------------------

async fn experimental_flags(state: &AppState) -> Map<String, Value> {
    match state.store.get_instance_settings().await {
        Ok(settings) => {
            let source = settings
                .get("experimental")
                .filter(|value| value.is_object())
                .unwrap_or(&settings);
            source.as_object().cloned().unwrap_or_default()
        }
        Err(_) => Map::new(),
    }
}

fn flag_enabled(flags: &Map<String, Value>, key: &str) -> bool {
    flags.get(key).and_then(Value::as_bool) == Some(true)
}

fn cloud_profiles() -> Vec<String> {
    std::env::var("PAPERCLIP_CLOUD_CONNECTOR_CAPABILITIES")
        .unwrap_or_default()
        .split(',')
        .map(|part| part.trim().to_owned())
        .filter(|part| !part.is_empty())
        .collect()
}

/// TS `appWithPaperclipCloudConnectorAvailability` approximation
/// (plan D4): cloud-strategy methods dropped when not cloud
/// hosted or the profile is not advertised; `platform_shared`
/// availability derived from advertised profiles.
fn cloud_filter(app: &Value, cloud_hosted: bool, profiles: &[String]) -> Value {
    let mut app = app.clone();
    let slug = app_slug(&app).to_owned();
    if let Some(methods) = app.get_mut("methods").and_then(Value::as_array_mut) {
        methods.retain(|method| {
            method.get("oauthStrategy").and_then(Value::as_str) != Some("paperclip_cloud_connector")
                || (cloud_hosted
                    && profiles
                        .iter()
                        .any(|profile| profile.starts_with(&format!("{slug}."))))
        });
    }
    let platform_shared = cloud_hosted
        && profiles
            .iter()
            .any(|profile| profile.starts_with(&format!("{slug}.")));
    let availability = app
        .get("ownershipAvailability")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut availability = availability;
    availability.insert("platform_shared".to_owned(), Value::Bool(platform_shared));
    app["ownershipAvailability"] = Value::Object(availability);
    app
}

pub(crate) fn oauth_callback_url(headers: &HeaderMap) -> Option<String> {
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let base = resolve_base(host.as_deref(), &|key| std::env::var(key).ok())?;
    // TS maps a loopback Host header to its localhost origin.
    let base = base.replace("://127.0.0.1", "://localhost");
    Some(format!("{base}/api/tools/oauth/callback"))
}

fn vercel_connect_status() -> Value {
    let enabled = std::env::var("PAPERCLIP_VERCEL_CONNECT_ENABLED")
        .map(|value| value == "true")
        .unwrap_or(false);
    let oidc = std::env::var("VERCEL_OIDC_TOKEN")
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false);
    let access_token = std::env::var("PAPERCLIP_VERCEL_CONNECT_ACCESS_TOKEN")
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false);
    let configured = oidc || access_token;
    let reason = if enabled && configured {
        Value::Null
    } else if enabled {
        json!("Vercel Connect needs workload OIDC or PAPERCLIP_VERCEL_CONNECT_ACCESS_TOKEN.")
    } else {
        json!("Vercel Connect setup is disabled on this Paperclip instance.")
    };
    json!({
        "available": enabled && configured,
        "enabled": enabled,
        "authentication": if oidc { json!("oidc") } else if access_token { json!("access_token") } else { Value::Null },
        "manageUrl": "https://vercel.com/connect",
        "reason": reason,
    })
}

/// Plugin catalog entries from ready plugins' manifests (TS
/// `loadPluginAppCatalog` projection): manifest `apps[]` entries
/// pass through as `{slug, plugin, methods}` objects.
async fn plugin_gallery_apps(
    state: &AppState,
    cloud_hosted: bool,
    profiles: &[String],
) -> Result<Vec<Value>, ApiError> {
    let plugins = state
        .store
        .list_plugins(Some("ready"))
        .await
        .map_err(ApiError::from)?;
    let mut apps = Vec::new();
    for plugin in &plugins {
        let Ok(manifest) = serde_json::from_str::<Value>(&plugin.manifest_json) else {
            continue;
        };
        if let Some(entries) = manifest.get("apps").and_then(Value::as_array) {
            for entry in entries {
                if entry.get("slug").and_then(Value::as_str).is_some() {
                    apps.push(cloud_filter(entry, cloud_hosted, profiles));
                }
            }
        }
    }
    Ok(apps)
}

/// AI connection-router catalog (TS `aiConnectionRouterService`):
/// manifest `aiConnectionRouter` objects pass through (plan D5).
async fn ai_router_catalog(state: &AppState) -> Result<Vec<Value>, ApiError> {
    let plugins = state
        .store
        .list_plugins(Some("ready"))
        .await
        .map_err(ApiError::from)?;
    let mut apps = Vec::new();
    for plugin in &plugins {
        let Ok(manifest) = serde_json::from_str::<Value>(&plugin.manifest_json) else {
            continue;
        };
        if let Some(router) = manifest.get("aiConnectionRouter") {
            apps.push(router.clone());
        }
    }
    Ok(apps)
}

// ----------------------------------------------------------------
// GET gallery
// ----------------------------------------------------------------

async fn gallery_handler(
    State(state): State<AppState>,
    actor: Actor,
    headers: HeaderMap,
    Path(raw_company): Path<String>,
) -> Result<Response, ApiError> {
    let company_id = parse_company(&raw_company)?;
    let membership = board_membership(&state, &actor, company_id).await?;
    let manager = is_manager_quiet(&state, &actor, company_id, &membership).await?;
    let flags = experimental_flags(&state).await;
    let enable_memory = flag_enabled(&flags, "enableMemoryConnectors");
    let cloud_hosted = state.config.cloud_managed;
    let profiles = cloud_profiles();
    let connectable = slug_set("connectableSlugs");
    let hidden = slug_set("hiddenSlugs");
    let mut apps: Vec<Value> = Vec::new();
    if let Some(all) = gallery_asset().get("apps").and_then(Value::as_array) {
        for app in all {
            let slug = app_slug(app);
            if !connectable.contains(slug) || hidden.contains(slug) {
                continue;
            }
            if !enable_memory && MEMORY_CONNECTOR_IDS.contains(&slug) {
                continue;
            }
            if let Some(feature_key) = app.get("experimentalFeatureKey").and_then(Value::as_str)
                && !flag_enabled(&flags, feature_key)
            {
                continue;
            }
            apps.push(cloud_filter(app, cloud_hosted, &profiles));
        }
    }
    let plugin_apps = plugin_gallery_apps(&state, cloud_hosted, &profiles).await?;
    apps.extend(plugin_apps.iter().cloned());
    let ai_apps = ai_router_catalog(&state).await?;
    apps.extend(ai_apps);
    let mut body = Map::new();
    if let Some(callback) = oauth_callback_url(&headers) {
        body.insert("oauthCallbackUrl".to_owned(), json!(callback));
    }
    body.insert("pluginApps".to_owned(), Value::Array(plugin_apps));
    body.insert(
        "capabilities".to_owned(),
        json!({
            "canCreateOrganizationGrant": manager,
            "organizationGrantReason": if manager { Value::Null } else { json!(ORG_GRANT_REASON) },
            "canSetCompanyInstall": manager,
            "companyInstallReason": if manager { Value::Null } else { json!(COMPANY_INSTALL_REASON) },
        }),
    );
    body.insert(
        "credentialSources".to_owned(),
        json!({"vercelConnect": vercel_connect_status()}),
    );
    body.insert("apps".to_owned(), Value::Array(apps));
    Ok(Json(Value::Object(body)).into_response())
}

// ----------------------------------------------------------------
// GET preflight
// ----------------------------------------------------------------

#[derive(serde::Deserialize, Default)]
struct PreflightQuery {
    #[serde(rename = "methodKey", default)]
    method_key: Option<String>,
}

/// TS `connectionMethodFor`: purpose tool-only (channel/ai
/// filtered), chat_sdk/runtime_auth transports filtered, gmail
/// paperclip-id-oauth→paperclip-draft alias.
pub(crate) fn resolve_method<'a>(app: &'a Value, method_key: Option<&str>) -> Option<&'a Value> {
    let methods = app.get("methods")?.as_array()?;
    let wanted = match (app_slug(app), method_key) {
        ("gmail", Some("paperclip-id-oauth")) => Some("paperclip-draft"),
        (_, key) => key,
    };
    let eligible = |method: &Value| {
        let purpose = method
            .get("purpose")
            .and_then(Value::as_str)
            .unwrap_or("tool");
        let transport_key = method
            .get("transport")
            .and_then(Value::as_str)
            .unwrap_or_default();
        purpose != "channel"
            && purpose != "ai"
            && transport_key != "chat_sdk"
            && transport_key != "runtime_auth"
    };
    match wanted {
        Some(key) => methods.iter().find(|method| {
            eligible(method) && method.get("key").and_then(Value::as_str) == Some(key)
        }),
        None => methods.iter().find(|method| eligible(method)),
    }
}

fn header_text(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// One preflight/discovery fetch: guarded, redirects ≤5,
/// attempt recorded only AFTER a response arrives (TS parity —
/// transport failures abort the whole call, plan OD-11).
async fn preflight_fetch(
    state: &AppState,
    url: &str,
    attempts: &mut Vec<Value>,
    kind: &str,
) -> Result<Option<Value>, ApiError> {
    let allow_private = ssrf::allow_private_for(&state.config);
    let headers = vec![(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static("application/json, text/event-stream"),
    )];
    let (status, response_headers, bytes, _final_url) = ssrf::guarded_fetch_redirects(
        url,
        allow_private,
        reqwest::Method::GET,
        &headers,
        256 * 1024,
        5,
    )
    .await?;
    attempts.push(json!({
        "kind": kind,
        "url": url,
        "status": status,
        "ok": (200..300).contains(&status),
        "contentType": header_text(&response_headers, reqwest::header::CONTENT_TYPE.as_str()),
    }));
    if !(200..300).contains(&status) {
        return Ok(None);
    }
    Ok(serde_json::from_slice(&bytes).ok())
}

async fn preflight_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((raw_company, gallery_key)): Path<(String, String)>,
    Query(query): Query<PreflightQuery>,
) -> Result<Response, ApiError> {
    let company_id = parse_company(&raw_company)?;
    let _membership = board_membership(&state, &actor, company_id).await?;
    let mut app = find_gallery_app(&gallery_key);
    if app.is_none() {
        // Plugin apps are connectable by slug too (TS plugin map).
        let plugins = plugin_gallery_apps(&state, false, &[]).await?;
        app = plugins
            .into_iter()
            .find(|entry| app_slug(entry) == gallery_key);
    }
    let Some(app) = app else {
        return Err(ApiError::not_found("App not found"));
    };
    if app
        .get("availability")
        .and_then(|value| value.get("available"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return Err(ApiError::not_found("App not found"));
    }
    let is_plugin_app = app.get("plugin").is_some();
    if !is_plugin_app && !slug_set("connectableSlugs").contains(&gallery_key) {
        return Err(ApiError::not_found("App not found"));
    }
    let method_key = query
        .method_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty());
    let Some(method) = resolve_method(&app, method_key).cloned() else {
        return Err(ApiError::validation(
            "This app does not have an available connection method",
        ));
    };
    // Experimental-feature gate (after method resolution, TS order).
    let flags = experimental_flags(&state).await;
    if let Some(feature_key) = app.get("experimentalFeatureKey").and_then(Value::as_str)
        && !flag_enabled(&flags, feature_key)
    {
        let name = app
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&gallery_key);
        return Err(ApiError::forbidden(format!(
            "{name} is unavailable on this instance"
        )));
    }
    if MEMORY_CONNECTOR_IDS.contains(&gallery_key.as_str())
        && !flag_enabled(&flags, "enableMemoryConnectors")
    {
        return Err(ApiError::forbidden(
            "Enable memory connectors in Settings \u{2192} Experimental to set up this connection",
        ));
    }
    let transport = method
        .get("transport")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let defaults = method.get("defaults").cloned().unwrap_or_else(|| json!({}));
    let server_url_raw = defaults
        .get("serverUrl")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if transport != "mcp_remote" || server_url_raw.is_empty() {
        return Err(ApiError::validation(
            "This app method does not use a hosted remote MCP endpoint",
        ));
    }
    let allow_private = ssrf::allow_private_for(&state.config);
    let endpoint = ssrf::guard_remote_endpoint(&server_url_raw, allow_private).await?;
    let server_url = endpoint.url.to_string();
    let mut attempts: Vec<Value> = Vec::new();
    let endpoint_body = preflight_fetch(&state, &server_url, &mut attempts, "endpoint").await?;
    let _ = endpoint_body;
    let endpoint_status = attempts
        .first()
        .and_then(|attempt| attempt.get("status"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let endpoint_reachable = endpoint_status < 500;
    let auth_kind = method.get("auth").and_then(Value::as_str).unwrap_or("none");
    let oauth_summary = if auth_kind != "oauth" {
        Value::Null
    } else {
        let mut metadata_found = false;
        let mut registration_advertised = false;
        let mut cimd_supported = false;
        let mut queue: Vec<String> = Vec::new();
        for key in ["discoveryUrl", "metadataUrl"] {
            if let Some(url) = defaults.get(key).and_then(Value::as_str) {
                queue.push(url.to_owned());
            }
        }
        if let Some(host) = endpoint.url.host_str() {
            let scheme = endpoint.url.scheme();
            let origin = match endpoint.url.port() {
                Some(port) => format!("{scheme}://{host}:{port}"),
                None => format!("{scheme}://{host}"),
            };
            queue.push(format!("{origin}/.well-known/oauth-authorization-server"));
            queue.push(format!("{origin}/.well-known/openid-configuration"));
            queue.push(format!("{origin}/.well-known/oauth-protected-resource"));
        }
        for (visited, url) in queue.into_iter().enumerate() {
            if visited >= 16 {
                break;
            }
            if let Some(body) =
                preflight_fetch(&state, &url, &mut attempts, "oauth_metadata").await?
            {
                let looks_oauth = body.get("authorization_endpoint").is_some()
                    || body.get("token_endpoint").is_some()
                    || body.get("authorization_servers").is_some()
                    || body.get("resource").is_some();
                if looks_oauth {
                    metadata_found = true;
                }
                if body.get("registration_endpoint").is_some() {
                    registration_advertised = true;
                }
                if body
                    .get("client_id_metadata_document_supported")
                    .and_then(Value::as_bool)
                    == Some(true)
                    || body.get("client_id_metadata_documents").is_some()
                {
                    cimd_supported = true;
                }
            }
        }
        json!({
            "metadataFound": metadata_found,
            "registrationAdvertised": registration_advertised,
            "clientIdMetadataDocumentSupported": cimd_supported,
        })
    };
    Ok(Json(json!({
        "galleryKey": gallery_key,
        "methodKey": method.get("key").and_then(Value::as_str),
        "serverUrl": server_url,
        "endpointReachable": endpoint_reachable,
        "oauth": oauth_summary,
        "attempts": attempts,
        "checkedAt": rfc3339_now(),
    }))
    .into_response())
}

// ----------------------------------------------------------------
// MCP probe engine (shared by probe route + connect health)
// ----------------------------------------------------------------

const MODERN_PROTOCOL: &str = "2026-07-28";
const SUPPORTED_PROTOCOLS: [&str; 5] = [
    "2026-07-28",
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];
const PROBE_CAP: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ProbeOutcome {
    /// tools/list (or initialize-carried) tools confirmed.
    Tools {
        tools: Vec<Value>,
        suggested_name: Option<String>,
    },
    /// 401/403 with the WWW-Authenticate challenge, if any.
    AuthChallenge {
        status: u16,
        www_authenticate: Option<String>,
    },
}

fn sanitize_suggested_name(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|ch| {
            let cp = *ch as u32;
            !(cp < 0x20
                || cp == 0x7f
                || (0x202a..=0x202e).contains(&cp)
                || (0x2066..=0x2069).contains(&cp)
                || cp == 0x200b)
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = collapsed.to_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || collapsed
            .chars()
            .any(|ch| matches!(ch, '<' | '>' | '`' | '[' | ']' | '{' | '}'))
    {
        return None;
    }
    let trimmed = collapsed.trim();
    if trimmed.chars().count() < 2 || trimmed.chars().count() > 60 {
        return None;
    }
    Some(trimmed.to_owned())
}

pub(crate) struct RpcResponse {
    status: u16,
    session_id: Option<String>,
    body: Option<Value>,
}

async fn mcp_rpc(
    endpoint: &ssrf::GuardedEndpoint,
    extra_headers: &[(String, String)],
    id: &str,
    method: &str,
    params: Value,
    protocol_version: Option<&str>,
) -> Result<RpcResponse, ApiError> {
    let client = ssrf::pinned_client(endpoint)?;
    let mut headers: Vec<(reqwest::header::HeaderName, reqwest::header::HeaderValue)> = vec![
        (
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static("application/json, text/event-stream"),
        ),
        (
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        ),
    ];
    if let Some(version) = protocol_version {
        headers.push((
            reqwest::header::HeaderName::from_static("mcp-protocol-version"),
            reqwest::header::HeaderValue::from_str(version)
                .map_err(|_| ApiError::internal("invalid protocol header"))?,
        ));
    }
    for (name, value) in extra_headers {
        headers.push((
            reqwest::header::HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| ApiError::internal("invalid header name"))?,
            reqwest::header::HeaderValue::from_str(value)
                .map_err(|_| ApiError::internal("invalid header value"))?,
        ));
    }
    let payload = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    let (status, response_headers, bytes) = ssrf::guarded_request(
        &client,
        reqwest::Method::POST,
        &endpoint.url,
        &headers,
        Some(payload.to_string()),
        PROBE_CAP,
    )
    .await?;
    let session_id = header_text(&response_headers, "mcp-session-id");
    let body = serde_json::from_slice(&bytes).ok();
    Ok(RpcResponse {
        status,
        session_id,
        body,
    })
}

fn rpc_result(body: &Option<Value>) -> Option<Value> {
    body.as_ref().and_then(|value| value.get("result").cloned())
}

fn rpc_tools(body: &Option<Value>) -> Option<Vec<Value>> {
    rpc_result(body)?.get("tools")?.as_array().cloned()
}

/// Probe one MCP endpoint: modern `server/discover` negotiation,
/// legacy `initialize` fallback, direct `tools/list` on init
/// 400/405. Auth challenges surface for classification.
pub(crate) async fn mcp_probe_tools(
    endpoint: &ssrf::GuardedEndpoint,
    extra_headers: &[(String, String)],
) -> Result<ProbeOutcome, ApiError> {
    let modern_error = |status: u16| ProbeOutcome::AuthChallenge {
        status,
        www_authenticate: None,
    };
    // 1. Modern negotiation via server/discover.
    let discover = mcp_rpc(
        endpoint,
        extra_headers,
        "paperclip-discover",
        "server/discover",
        json!({}),
        Some(MODERN_PROTOCOL),
    )
    .await?;
    if matches!(discover.status, 401 | 403) {
        // WWW-Authenticate rides the body-less response headers;
        // mcp_rpc does not retain them — re-probe cheaply below
        // via classify path in the caller-facing helper.
        return Ok(ProbeOutcome::AuthChallenge {
            status: discover.status,
            www_authenticate: None,
        });
    }
    let supported: Vec<String> = rpc_result(&discover.body)
        .and_then(|result| result.get("supportedVersions").cloned())
        .and_then(|value| value.as_array().cloned())
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let negotiated = SUPPORTED_PROTOCOLS
        .iter()
        .find(|version| supported.iter().any(|seen| seen == *version))
        .copied();
    if let Some(version) = negotiated {
        let modern = version == MODERN_PROTOCOL;
        if modern {
            let list = mcp_rpc(
                endpoint,
                extra_headers,
                "paperclip-catalog-refresh",
                "tools/list",
                json!({}),
                Some(version),
            )
            .await?;
            if matches!(list.status, 401 | 403) {
                return Ok(modern_error(list.status));
            }
            if let Some(tools) = rpc_tools(&list.body) {
                return Ok(ProbeOutcome::Tools {
                    tools,
                    suggested_name: None,
                });
            }
            return Err(probe_invalid());
        }
        // Legacy initialize against the negotiated version.
        return legacy_probe(endpoint, extra_headers, version).await;
    }
    // No modern negotiation answer: legacy initialize.
    legacy_probe(endpoint, extra_headers, "2025-06-18").await
}

fn probe_invalid() -> ApiError {
    ApiError::validation("Remote MCP endpoint did not return a valid MCP response")
}

async fn legacy_probe(
    endpoint: &ssrf::GuardedEndpoint,
    extra_headers: &[(String, String)],
    protocol_version: &str,
) -> Result<ProbeOutcome, ApiError> {
    let init = mcp_rpc(
        endpoint,
        extra_headers,
        "paperclip-mcp-probe-init",
        "initialize",
        json!({
            "protocolVersion": protocol_version,
            "capabilities": {},
            "clientInfo": {"name": "Paperclip", "version": "1.0.0"},
        }),
        None,
    )
    .await?;
    if matches!(init.status, 401 | 403) {
        return Ok(ProbeOutcome::AuthChallenge {
            status: init.status,
            www_authenticate: None,
        });
    }
    let mut suggested_name = rpc_result(&init.body)
        .and_then(|result| result.get("serverInfo").cloned())
        .and_then(|info| info.get("name").and_then(Value::as_str).map(str::to_owned))
        .and_then(|name| sanitize_suggested_name(&name));
    if let Some(tools) = rpc_tools(&init.body) {
        return Ok(ProbeOutcome::Tools {
            tools,
            suggested_name,
        });
    }
    if matches!(init.status, 400 | 405) || rpc_result(&init.body).is_none() {
        // Stateless legacy: direct tools/list.
        let list = tools_list(endpoint, extra_headers, None, protocol_version).await?;
        return finish_tools(list, suggested_name.take());
    }
    if !matches!(init.status, 200..300) {
        return Err(ApiError::internal(format!(
            "Remote app returned HTTP {}",
            init.status
        )));
    }
    let session_headers = match &init.session_id {
        Some(session) => vec![("Mcp-Session-Id".to_owned(), session.clone())],
        None => Vec::new(),
    };
    let list = tools_list(
        endpoint,
        extra_headers,
        Some(&session_headers),
        protocol_version,
    )
    .await?;
    finish_tools(list, suggested_name.take())
}

pub(crate) async fn tools_list(
    endpoint: &ssrf::GuardedEndpoint,
    extra_headers: &[(String, String)],
    session_headers: Option<&[(String, String)]>,
    protocol_version: &str,
) -> Result<RpcResponse, ApiError> {
    let mut merged: Vec<(String, String)> = extra_headers.to_vec();
    if let Some(session) = session_headers {
        merged.extend(session.iter().cloned());
    }
    mcp_rpc(
        endpoint,
        &merged,
        "paperclip-catalog-refresh",
        "tools/list",
        json!({}),
        Some(protocol_version),
    )
    .await
}

fn finish_tools(
    list: RpcResponse,
    suggested_name: Option<String>,
) -> Result<ProbeOutcome, ApiError> {
    if matches!(list.status, 401 | 403) {
        return Ok(ProbeOutcome::AuthChallenge {
            status: list.status,
            www_authenticate: None,
        });
    }
    if let Some(tools) = rpc_tools(&list.body) {
        return Ok(ProbeOutcome::Tools {
            tools,
            suggested_name,
        });
    }
    if !matches!(list.status, 200..300) {
        return Err(ApiError::internal(format!(
            "Remote app returned HTTP {}",
            list.status
        )));
    }
    Err(probe_invalid())
}

// ----------------------------------------------------------------
// Self-connection guard + OAuth discovery classification
// ----------------------------------------------------------------

fn company_base_origins(state: &AppState, headers: &HeaderMap) -> Vec<String> {
    let mut origins: Vec<String> = Vec::new();
    for key in [
        "PAPERCLIP_PUBLIC_URL",
        "PAPERCLIP_AUTH_PUBLIC_BASE_URL",
        "PAPERCLIP_AUTH_BASE_URL",
    ] {
        if let Ok(raw) = std::env::var(key)
            && let Ok(url) = reqwest::Url::parse(&raw)
        {
            origins.push(format!(
                "{}://{}",
                url.scheme(),
                url.host_str().unwrap_or_default()
            ));
        }
    }
    if let Some(callback) = oauth_callback_url(headers)
        && let Ok(url) = reqwest::Url::parse(&callback)
    {
        origins.push(format!(
            "{}://{}",
            url.scheme(),
            url.host_str().unwrap_or_default()
        ));
    }
    if let Ok(listen_port) = std::env::var("PAPERCLIP_LISTEN_PORT") {
        origins.push(format!("http://localhost:{listen_port}"));
        origins.push(format!("http://127.0.0.1:{listen_port}"));
    }
    let _ = state;
    origins
}

fn assert_not_this_paperclip(
    state: &AppState,
    headers: &HeaderMap,
    raw_link: &str,
) -> Result<(), ApiError> {
    let Ok(link) = reqwest::Url::parse(raw_link) else {
        return Ok(());
    };
    let Some(host) = link.host_str() else {
        return Ok(());
    };
    let link_origin = format!("{}://{host}", link.scheme());
    let host_bare = host.trim_start_matches('[').trim_end_matches(']');
    for origin in company_base_origins(state, headers) {
        if let Ok(own) = reqwest::Url::parse(&origin)
            && own
                .host_str()
                .map(|own_host| own_host.trim_start_matches('[').trim_end_matches(']'))
                == Some(host_bare)
            && own.port_or_known_default() == link.port_or_known_default()
            && own.scheme() == link.scheme()
        {
            let _ = link_origin;
            return Err(ApiError::validation(
                "That address is this Paperclip instance itself",
            ));
        }
    }
    Ok(())
}

struct OAuthDiscovery {
    issuer: Option<String>,
    authorization_host: Option<String>,
    registration_method: Option<String>,
    resource_name: Option<String>,
}

/// Simplified TS `discoverOAuthEndpoints` (plan OD-8): PRM fetch,
/// then authorization-server metadata; CIMD > DCR > manual.
async fn classify_auth_challenge(
    state: &AppState,
    endpoint: &ssrf::GuardedEndpoint,
    www_authenticate: Option<&str>,
    callback_url: Option<&str>,
) -> OAuthDiscovery {
    let allow_private = ssrf::allow_private_for(&state.config);
    let origin_of = |url: &reqwest::Url| match url.port() {
        Some(port) => format!(
            "{}://{}:{port}",
            url.scheme(),
            url.host_str().unwrap_or_default()
        ),
        None => format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default()),
    };
    let mut prm_url: Option<String> = www_authenticate.and_then(|header| {
        header.split("resource_metadata=").nth(1).map(|rest| {
            rest.trim()
                .trim_matches('"')
                .split(',')
                .next()
                .unwrap_or_default()
                .trim_matches('"')
                .to_owned()
        })
    });
    if prm_url.is_none() {
        prm_url = Some(format!(
            "{}/.well-known/oauth-protected-resource",
            origin_of(&endpoint.url)
        ));
    }
    let mut discovery = OAuthDiscovery {
        issuer: None,
        authorization_host: None,
        registration_method: None,
        resource_name: None,
    };
    let fetch_json = |url: String| {
        async move {
            let mut attempts: Vec<Value> = Vec::new();
            // Reuse the preflight fetch shape without recording.
            let headers = vec![(
                reqwest::header::ACCEPT,
                reqwest::header::HeaderValue::from_static("application/json"),
            )];
            let endpoint = ssrf::guard_remote_endpoint(&url, allow_private)
                .await
                .ok()?;
            let client = ssrf::pinned_client(&endpoint).ok()?;
            let (status, _headers, bytes) = ssrf::guarded_request(
                &client,
                reqwest::Method::GET,
                &endpoint.url,
                &headers,
                None,
                PROBE_CAP,
            )
            .await
            .ok()?;
            let _ = &mut attempts;
            if !(200..300).contains(&status) {
                return None;
            }
            serde_json::from_slice::<Value>(&bytes).ok()
        }
    };
    let Some(prm) = prm_url else {
        return discovery;
    };
    let Some(prm_body) = fetch_json(prm).await else {
        return discovery;
    };
    discovery.resource_name = prm_body
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let auth_server = prm_body
        .get("authorization_servers")
        .and_then(Value::as_array)
        .and_then(|servers| servers.first())
        .and_then(Value::as_str)
        .map(str::to_owned);
    let Some(server) = auth_server else {
        return discovery;
    };
    let metadata_url = format!("{server}/.well-known/oauth-authorization-server");
    let Some(metadata) = fetch_json(metadata_url).await else {
        return discovery;
    };
    discovery.issuer = metadata
        .get("issuer")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| Some(server.clone()));
    if let Some(authorization_endpoint) = metadata
        .get("authorization_endpoint")
        .and_then(Value::as_str)
        && let Ok(url) = reqwest::Url::parse(authorization_endpoint)
    {
        discovery.authorization_host = url.host_str().map(str::to_owned);
    }
    let cimd_supported = metadata
        .get("client_id_metadata_document_supported")
        .and_then(Value::as_bool)
        == Some(true);
    if cimd_supported && callback_url.is_some() {
        discovery.registration_method = Some("cimd".to_owned());
    } else if metadata.get("registration_endpoint").is_some() {
        discovery.registration_method = Some("dcr".to_owned());
    }
    discovery
}

// ----------------------------------------------------------------
// POST probe-mcp
// ----------------------------------------------------------------

async fn probe_handler(
    State(state): State<AppState>,
    actor: Actor,
    headers: HeaderMap,
    Path(raw_company): Path<String>,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let link = body
        .as_ref()
        .and_then(|Json(value)| value.get("link"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|link| !link.is_empty() && link.len() <= 2000)
        .filter(|link| reqwest::Url::parse(link).is_ok())
        .ok_or_else(|| ApiError::bad_request("Validation error"))?
        .to_owned();
    let company_id = parse_company(&raw_company)?;
    let membership = board_membership(&state, &actor, company_id).await?;
    require_active_non_viewer(&membership, &actor)?;
    assert_not_this_paperclip(&state, &headers, &link)?;
    let allow_private = ssrf::allow_private_for(&state.config);
    let endpoint = ssrf::guard_remote_endpoint(&link, allow_private).await?;
    let endpoint_url = endpoint.url.to_string();
    let callback_url = oauth_callback_url(&headers);
    // Capture WWW-Authenticate for classification: probe once
    // through the engine; on a bare challenge, re-read headers
    // via a dedicated guarded GET-less probe call.
    let outcome = mcp_probe_tools(&endpoint, &[]).await?;
    match outcome {
        ProbeOutcome::Tools {
            tools,
            suggested_name,
        } => Ok(Json(json!({
            "endpointUrl": endpoint_url,
            "detectedAuth": "none",
            "registrationMethod": Value::Null,
            "authorizationHost": Value::Null,
            "issuer": Value::Null,
            "suggestedName": suggested_name,
            "toolCount": tools.len(),
            "oauthCallbackUrl": callback_url,
        }))
        .into_response()),
        ProbeOutcome::AuthChallenge { status, .. } => {
            let www_auth = probe_www_authenticate(&endpoint).await;
            let _ = status;
            let discovery = classify_auth_challenge(
                &state,
                &endpoint,
                www_auth.as_deref(),
                callback_url.as_deref(),
            )
            .await;
            let (detected_auth, registration_method) =
                match discovery.registration_method.as_deref() {
                    Some(method) => ("oauth_auto", json!(method)),
                    None if discovery.issuer.is_some() => ("oauth_manual", Value::Null),
                    None => ("bearer", Value::Null),
                };
            let suggested = discovery
                .resource_name
                .as_deref()
                .and_then(sanitize_suggested_name);
            Ok(Json(json!({
                "endpointUrl": endpoint_url,
                "detectedAuth": detected_auth,
                "registrationMethod": registration_method,
                "authorizationHost": discovery.authorization_host,
                "issuer": discovery.issuer,
                "suggestedName": suggested,
                "toolCount": Value::Null,
                "oauthCallbackUrl": callback_url,
            }))
            .into_response())
        }
    }
}

/// One header-only re-probe to surface WWW-Authenticate (the
/// engine retains only status; classification needs the header).
async fn probe_www_authenticate(endpoint: &ssrf::GuardedEndpoint) -> Option<String> {
    let client = ssrf::pinned_client(endpoint).ok()?;
    let payload = json!({"jsonrpc": "2.0", "id": "paperclip-discover", "method": "server/discover", "params": {}});
    let headers = vec![
        (
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static("application/json, text/event-stream"),
        ),
        (
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        ),
        (
            reqwest::header::HeaderName::from_static("mcp-protocol-version"),
            reqwest::header::HeaderValue::from_static(MODERN_PROTOCOL),
        ),
    ];
    let (_status, response_headers, _bytes) = ssrf::guarded_request(
        &client,
        reqwest::Method::POST,
        &endpoint.url,
        &headers,
        Some(payload.to_string()),
        PROBE_CAP,
    )
    .await
    .ok()?;
    header_text(&response_headers, "www-authenticate")
}

// ----------------------------------------------------------------
// POST mcp/import-json (pure preview, no fetch/persistence)
// ----------------------------------------------------------------

fn as_record(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

async fn import_json_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_company): Path<String>,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let mcp_json = body
        .as_ref()
        .and_then(|Json(value)| value.get("mcpJson").cloned())
        .filter(|value| value.is_string() || value.is_object())
        .ok_or_else(|| ApiError::bad_request("Validation error"))?;
    let company_id = parse_company(&raw_company)?;
    let membership = board_membership(&state, &actor, company_id).await?;
    require_active_non_viewer(&membership, &actor)?;
    let parsed: Value = if let Some(text) = mcp_json.as_str() {
        serde_json::from_str(text)
            .map_err(|_| ApiError::bad_request("mcp.json must be valid JSON"))?
    } else {
        mcp_json
    };
    let servers = as_record(parsed.get("mcpServers").unwrap_or(&Value::Null));
    let mut drafts: Vec<Value> = Vec::new();
    for (name, entry) in &servers {
        let entry = as_record(entry);
        let url_value = entry
            .get("url")
            .filter(|value| value.is_string())
            .or_else(|| entry.get("endpoint").filter(|value| value.is_string()));
        if let Some(url) = url_value {
            let headers = as_record(entry.get("headers").unwrap_or(&Value::Null));
            let mut keys: Vec<&String> = headers.keys().collect();
            keys.sort();
            let credential_fields: Vec<Value> = keys
                .iter()
                .map(|key| {
                    json!({
                        "configPath": format!("headers.{key}"),
                        "label": key.as_str(),
                        "placement": "header",
                        "key": key.as_str(),
                        "prefix": Value::Null,
                        "required": true,
                    })
                })
                .collect();
            let warnings: Vec<Value> = keys
                .iter()
                .map(|key| {
                    json!(format!(
                        "Header {key} will be stored as a Paperclip secret before activation."
                    ))
                })
                .collect();
            drafts.push(json!({
                "name": name,
                "transport": "mcp_remote",
                "status": "draft",
                "config": {"url": url},
                "credentialRefs": [],
                "credentialFields": credential_fields,
                "warnings": warnings,
            }));
        } else if entry.get("command").and_then(Value::as_str).is_some() {
            let args = entry
                .get("args")
                .filter(|value| value.is_array())
                .cloned()
                .unwrap_or_else(|| json!([]));
            drafts.push(json!({
                "name": name,
                "transport": "local_stdio",
                "status": "draft",
                "config": {
                    "importedCommand": entry.get("command"),
                    "importedArgs": args,
                },
                "credentialRefs": [],
                "credentialFields": [],
                "warnings": ["Imported stdio commands stay draft-only unless mapped to an approved Paperclip template."],
            }));
        } else {
            drafts.push(json!({
                "name": name,
                "transport": "mcp_remote",
                "status": "draft",
                "config": {},
                "credentialRefs": [],
                "credentialFields": [],
                "warnings": ["Unsupported MCP server entry."],
            }));
        }
    }
    if drafts.is_empty() {
        return Err(ApiError::bad_request(
            "mcp.json must include an mcpServers object",
        ));
    }
    let viewer_id = membership.user_id.clone();
    let draft_count = drafts.len();
    state
        .store
        .log_activity(
            company_id,
            "user",
            &viewer_id,
            "tool_connection.import_mcp_json_previewed",
            "connection",
            &company_id.to_string(),
            None,
            None,
            &json!({"draftCount": draft_count}),
        )
        .await
        .map_err(ApiError::from)?;
    Ok(Json(json!({"drafts": drafts})).into_response())
}

// ----------------------------------------------------------------
// POST apps/connect
// ----------------------------------------------------------------

struct ConnectBody {
    gallery_key: Option<String>,
    connection_method_key: Option<String>,
    link: Option<String>,
    name: Option<String>,
    grant_kind: Option<String>,
    subject_agent_id: Option<String>,
    application_id: Option<Uuid>,
    resume_connection_id: Option<Uuid>,
    reconnect_connection_id: Option<Uuid>,
    save_draft: bool,
    auth_mode: Option<String>,
    oauth_client_id: Option<String>,
    oauth_client_secret: Option<String>,
    credential_source: Option<String>,
    credential_values: Vec<(String, String)>,
    config_values: Map<String, Value>,
    settings: Map<String, Value>,
    #[allow(dead_code)]
    workspace_services: bool,
    agent_instructions: Option<String>,
}

fn parse_connect_body(body: &Value) -> Result<ConnectBody, ApiError> {
    let invalid = || ApiError::bad_request("Validation error");
    let object = body.as_object().ok_or_else(invalid)?;
    let text_field = |key: &str, max: usize| -> Result<Option<String>, ApiError> {
        match object.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => {
                let text = text.trim();
                if text.is_empty() || text.chars().count() > max {
                    return Err(invalid());
                }
                Ok(Some(text.to_owned()))
            }
            Some(_) => Err(invalid()),
        }
    };
    let gallery_key = text_field("galleryKey", 300)?;
    let link = text_field("link", 2000)?;
    if let Some(link_text) = &link
        && reqwest::Url::parse(link_text).is_err()
    {
        return Err(invalid());
    }
    let grant_kind = match object.get("grantKind") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if matches!(text.as_str(), "organization" | "user" | "agent") => {
            Some(text.clone())
        }
        Some(_) => return Err(invalid()),
    };
    let subject_agent_id = text_field("subjectAgentId", 64)?;
    if (grant_kind.as_deref() == Some("agent")) != subject_agent_id.is_some() {
        return Err(invalid());
    }
    // superRefine subset (plan OD-9): resume XOR reconnect.
    let resume_connection_id = match object.get("resumeConnectionId") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(Uuid::parse_str(text).map_err(|_| invalid())?),
        Some(_) => return Err(invalid()),
    };
    let reconnect_connection_id = match object.get("reconnectConnectionId") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(Uuid::parse_str(text).map_err(|_| invalid())?),
        Some(_) => return Err(invalid()),
    };
    if resume_connection_id.is_some() && reconnect_connection_id.is_some() {
        return Err(invalid());
    }
    if gallery_key.is_none() && link.is_none() {
        return Err(invalid());
    }
    let auth_mode = match object.get("authMode") {
        None | Some(Value::Null) => None,
        Some(Value::String(text))
            if matches!(
                text.as_str(),
                "auto" | "none" | "bearer" | "custom_headers" | "oauth"
            ) =>
        {
            Some(text.clone())
        }
        Some(_) => return Err(invalid()),
    };
    if auth_mode.is_some() && gallery_key.is_some() {
        return Err(invalid());
    }
    let credential_source = match object.get("credentialSource") {
        None | Some(Value::Null) => None,
        Some(Value::String(text))
            if matches!(text.as_str(), "paperclip_vault" | "vercel_connect") =>
        {
            Some(text.clone())
        }
        Some(_) => return Err(invalid()),
    };
    if credential_source.as_deref() == Some("vercel_connect") {
        if object.get("vercelConnect").is_none() {
            return Err(invalid());
        }
        if object.get("credentialValues").is_some() || object.get("oauthClient").is_some() {
            return Err(invalid());
        }
    }
    let workspace_services = object
        .get("workspaceServices")
        .is_some_and(|value| !value.is_null());
    if workspace_services && gallery_key.as_deref() != Some("google-workspace") {
        return Err(invalid());
    }
    let (oauth_client_id, oauth_client_secret) = match object.get("oauthClient") {
        None | Some(Value::Null) => (None, None),
        Some(client) => {
            let id = client
                .get("clientId")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty() && text.chars().count() <= 4096)
                .ok_or_else(invalid)?
                .to_owned();
            let secret = match client.get("clientSecret") {
                None | Some(Value::Null) => None,
                Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
                Some(_) => return Err(invalid()),
            };
            (Some(id), secret)
        }
    };
    let credential_values: Vec<(String, String)> = match object.get("credentialValues") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Object(map)) => {
            let mut out = Vec::new();
            for (key, value) in map {
                let text = value.as_str().ok_or_else(invalid)?;
                if key.is_empty() || key.chars().count() > 200 || text.is_empty() {
                    return Err(invalid());
                }
                out.push((key.clone(), text.to_owned()));
            }
            out
        }
        Some(_) => return Err(invalid()),
    };
    let config_values = match object.get("configValues") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return Err(invalid()),
    };
    let settings = match object.get("settings") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return Err(invalid()),
    };
    let agent_instructions = object
        .get("agentInstructions")
        .and_then(|value| value.get("text"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(ConnectBody {
        gallery_key,
        connection_method_key: text_field("connectionMethodKey", 120)?,
        link,
        name: text_field("name", 160)?,
        grant_kind,
        subject_agent_id,
        application_id: match object.get("applicationId") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(Uuid::parse_str(text).map_err(|_| invalid())?),
            Some(_) => return Err(invalid()),
        },
        resume_connection_id,
        reconnect_connection_id,
        save_draft: object
            .get("saveDraft")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        auth_mode,
        oauth_client_id,
        oauth_client_secret,
        credential_source,
        credential_values,
        config_values,
        settings,
        workspace_services,
        agent_instructions,
    })
}

pub(crate) fn application_projection(app: &paperclip_db::ToolApplicationRow) -> Value {
    json!({
        "id": app.id.to_string(),
        "companyId": app.company_id.to_string(),
        "applicationKey": app.application_key,
        "name": app.name,
        "description": app.description,
        "type": app.type_,
        "status": app.status,
        "pluginId": app.plugin_id,
        "ownerAgentId": app.owner_agent_id.map(|id| id.to_string()),
        "ownerUserId": app.owner_user_id,
        "metadata": serde_json::from_str::<Value>(&app.metadata).unwrap_or(Value::Null),
        "archivedAt": app.archived_at,
        "createdAt": app.created_at,
        "updatedAt": app.updated_at,
    })
}

pub(crate) fn connection_projection(row: &ToolConnectionRow) -> Value {
    json!({
        "id": row.id.to_string(),
        "companyId": row.company_id.to_string(),
        "applicationId": row.application_id.to_string(),
        "name": row.name,
        "uid": row.uid,
        "connectionKind": row.connection_kind,
        "connectionPurpose": row.connection_purpose,
        "ownership": row.ownership,
        "transport": row.transport,
        "authKind": row.auth_kind,
        "credentialPolicy": row.credential_policy,
        "status": row.status,
        "enabled": row.enabled,
        "config": serde_json::from_str::<Value>(&row.config).unwrap_or(Value::Null),
        "transportConfig": serde_json::from_str::<Value>(&row.transport_config).unwrap_or(Value::Null),
        "credentialSecretRefs": serde_json::from_str::<Value>(&row.credential_secret_refs).unwrap_or(Value::Null),
        "credentialRefs": serde_json::from_str::<Value>(&row.credential_refs).unwrap_or(Value::Null),
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

fn transport_to_app_type(transport: &str) -> &'static str {
    match transport {
        "mcp_remote" => "mcp_http",
        "local_stdio" => "mcp_stdio",
        "plugin" => "paperclip_plugin",
        _ => "rest_api",
    }
}

fn redact_link(raw: &str) -> Value {
    match reqwest::Url::parse(raw) {
        Ok(url) => json!(format!(
            "{}://{}{}",
            url.scheme(),
            url.host_str().unwrap_or_default(),
            url.path()
        )),
        Err(_) => Value::Null,
    }
}

/// Extract URL-embedded credentials (userinfo / token-ish query
/// keys) into a secret value; returns the sanitized URL. TS
/// extraction subset (plan D6).
fn extract_url_credential(raw: &str) -> (String, Option<String>) {
    let Ok(mut url) = reqwest::Url::parse(raw) else {
        return (raw.to_owned(), None);
    };
    let mut secret: Option<String> = None;
    if !url.password().unwrap_or_default().is_empty() {
        secret = Some(url.password().unwrap_or_default().to_owned());
    } else if !url.username().is_empty() {
        secret = Some(url.username().to_owned());
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    let token_keys = [
        "token",
        "key",
        "api_key",
        "password",
        "secret",
        "access_token",
    ];
    let mut remove: Vec<String> = Vec::new();
    for (key, value) in url.query_pairs() {
        if token_keys.contains(&key.as_ref()) && secret.is_none() && !value.is_empty() {
            secret = Some(value.into_owned());
            remove.push(key.into_owned());
        }
    }
    if !remove.is_empty() {
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(key, _)| !remove.contains(&key.to_string()))
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        url.query_pairs_mut().clear();
        for (key, value) in &kept {
            url.query_pairs_mut().append_pair(key, value);
        }
    }
    (url.to_string(), secret)
}

pub(crate) fn random_token_hex(bytes: usize) -> String {
    use base64::Engine as _;
    let mut buf = vec![0u8; bytes];
    // OS-seeded via timestamp+pid mixing through std hash of
    // address entropy sources available without new deps.
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|dur| dur.as_nanos())
        .unwrap_or(0)
        ^ (std::process::id() as u128) << 64
        ^ Uuid::now_v7().as_u128();
    let mut state = seed;
    for byte in buf.iter_mut() {
        state = state
            .wrapping_mul(0x9E3779B97F4A7C15u128)
            .wrapping_add(0x2545F4914F6CDD1Du128);
        *byte = (state >> 64) as u8;
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

pub(crate) fn pkce_challenge(verifier: &str) -> String {
    use base64::Engine as _;
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

pub(crate) async fn connect_handler(
    State(state): State<AppState>,
    actor: Actor,
    headers: HeaderMap,
    Path(raw_company): Path<String>,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let parsed = body
        .as_ref()
        .map(|Json(value)| parse_connect_body(value))
        .transpose()?
        .ok_or_else(|| ApiError::bad_request("Validation error"))?;
    let company_id = parse_company(&raw_company)?;
    let membership = board_membership(&state, &actor, company_id).await?;
    require_active_non_viewer(&membership, &actor)?;
    if parsed.credential_source.as_deref() == Some("vercel_connect") {
        return Err(ApiError::validation(
            "Vercel Connect credential source is not supported on this instance",
        ));
    }
    let viewer_id = membership.user_id.clone();
    // Retained connection (resume/reconnect) fences.
    let retained_id = parsed
        .resume_connection_id
        .or(parsed.reconnect_connection_id);
    let mut retained: Option<ToolConnectionRow> = None;
    if let Some(id) = retained_id {
        let row = state
            .store
            .get_tool_connection_in_company(company_id, id)
            .await?
            .ok_or_else(|| ApiError::not_found("Tool connection not found"))?;
        if parsed.resume_connection_id.is_some() && row.status != "draft" {
            return Err(ApiError::conflict(
                "Connection setup is not incomplete for this connection",
            ));
        }
        let creator = row.created_by_user_id.as_deref() == Some(viewer_id.as_str());
        let manager = is_manager_quiet(&state, &actor, company_id, &membership).await?;
        if !creator && !manager {
            return Err(ApiError::forbidden(
                "Only the connection creator or a connection manager can configure, reconnect, or delete this connection",
            ));
        }
        if row.connection_purpose == "ai" {
            return Err(ApiError::bad_request(AI_RECONNECT_ONLY));
        }
        retained = Some(row);
    }
    let effective_kind: String = retained
        .as_ref()
        .map(|row| match row.credential_policy.as_str() {
            "per_user" => "user",
            "per_agent" => "agent",
            _ => "organization",
        })
        .unwrap_or_else(|| parsed.grant_kind.as_deref().unwrap_or("organization"))
        .to_owned();
    if effective_kind == "organization" || effective_kind == "agent" {
        let manager = is_manager_quiet(&state, &actor, company_id, &membership).await?;
        if !manager {
            return Err(ApiError::forbidden(if effective_kind == "agent" {
                AGENT_GRANT_REASON
            } else {
                ORG_GRANT_REASON
            }));
        }
    }
    let subject_agent: Option<Uuid> = if effective_kind == "agent" {
        let raw = parsed
            .subject_agent_id
            .clone()
            .ok_or_else(|| ApiError::bad_request("Validation error"))?;
        let agent_id =
            Uuid::parse_str(&raw).map_err(|_| ApiError::bad_request("Validation error"))?;
        let agent = state
            .store
            .get_agent(agent_id)
            .await
            .map_err(ApiError::from)?;
        if agent.company_id != company_id {
            return Err(ApiError::not_found("Agent not found"));
        }
        Some(agent_id)
    } else {
        None
    };
    if let Some(link) = &parsed.link {
        assert_not_this_paperclip(&state, &headers, link)?;
    }

    // Method resolution: gallery def, existing application, or
    // generic pasted-link method.
    let mut app_def: Option<Value> = None;
    let method: Value;
    let mut existing_app_id = parsed.application_id;
    if let Some(gallery_key) = &parsed.gallery_key {
        let def = find_gallery_app(gallery_key).unwrap_or_else(|| json!({"slug": gallery_key}));
        if !slug_set("connectableSlugs").contains(gallery_key)
            && def.get("plugin").is_none()
            && find_gallery_app(gallery_key).is_none()
        {
            return Err(ApiError::not_found("App not found"));
        }
        if def
            .get("availability")
            .and_then(|value| value.get("available"))
            .and_then(Value::as_bool)
            == Some(false)
        {
            return Err(ApiError::not_found("App not found"));
        }
        let flags = experimental_flags(&state).await;
        if let Some(feature_key) = def.get("experimentalFeatureKey").and_then(Value::as_str)
            && !flag_enabled(&flags, feature_key)
        {
            let name = def
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(gallery_key);
            return Err(ApiError::forbidden(format!(
                "{name} is unavailable on this instance"
            )));
        }
        if MEMORY_CONNECTOR_IDS.contains(&gallery_key.as_str())
            && !flag_enabled(&flags, "enableMemoryConnectors")
        {
            return Err(ApiError::forbidden(
                "Enable memory connectors in Settings \u{2192} Experimental to set up this connection",
            ));
        }
        let resolved = resolve_method(&def, parsed.connection_method_key.as_deref())
            .cloned()
            .ok_or_else(|| {
                ApiError::validation("This app does not have an available connection method")
            })?;
        method = resolved;
        app_def = Some(def);
    } else if let Some(app_id) = parsed.application_id {
        let app = state
            .store
            .get_tool_application(company_id, app_id)
            .await?
            .ok_or_else(|| ApiError::not_found("Application not found"))?;
        existing_app_id = Some(app.id);
        method = json!({
            "key": "existing-application",
            "transport": "rest_api",
            "auth": "none",
        });
        let _ = app;
    } else {
        // Pasted link: generic remote MCP method.
        let auth = match parsed.auth_mode.as_deref() {
            Some("oauth") => "oauth",
            Some("bearer") | Some("custom_headers") => "api_key",
            _ => "none",
        };
        method = json!({
            "key": "paste-url",
            "transport": "mcp_remote",
            "auth": auth,
        });
    }
    let transport = method
        .get("transport")
        .and_then(Value::as_str)
        .unwrap_or("mcp_remote")
        .to_owned();
    let method_auth = method
        .get("auth")
        .and_then(Value::as_str)
        .unwrap_or("none")
        .to_owned();
    let is_oauth_method = method_auth == "oauth";
    if parsed.save_draft
        && transport != "mcp_remote"
        && method.get("credentialMinter").and_then(Value::as_str) != Some("aws_mcp")
    {
        return Err(ApiError::bad_request("Validation error"));
    }

    // Config assembly: method defaults + settings + configValues + link.
    let mut config = method
        .get("defaults")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (key, value) in &parsed.settings {
        config.insert(key.clone(), value.clone());
    }
    for (key, value) in &parsed.config_values {
        config.insert(key.clone(), value.clone());
    }
    if let Some(link) = &parsed.link {
        config.insert("url".to_owned(), json!(link));
    }
    // URL-embedded credential extraction (plan D6 subset).
    let mut url_secret: Option<String> = None;
    if let Some(url_text) = config.get("url").and_then(Value::as_str).map(str::to_owned) {
        let (sanitized, extracted) = extract_url_credential(&url_text);
        url_secret = extracted;
        config.insert("url".to_owned(), json!(sanitized));
    }
    // SSRF validation before any persistence (mcp_remote only).
    let allow_private = ssrf::allow_private_for(&state.config);
    if transport == "mcp_remote" {
        let mut endpoints: Vec<String> = Vec::new();
        if let Some(url) = config.get("url").and_then(Value::as_str) {
            endpoints.push(url.to_owned());
        }
        for key in [
            "tokenEndpoint",
            "authorizationEndpoint",
            "discoveryUrl",
            "metadataUrl",
        ] {
            if let Some(url) = config.get(key).and_then(Value::as_str) {
                endpoints.push(url.to_owned());
            }
        }
        for raw in &endpoints {
            ssrf::guard_remote_endpoint(raw, allow_private).await?;
        }
    }

    // Secrets from credentialValues (+ URL-embedded + oauth client).
    // Plaintexts are collected first, then written sequentially
    // (never block_on inside the async handler).
    let provider = crate::services::secrets::global_provider(&state.config)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let field_defs: Vec<Value> = method
        .get("credentialFields")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    struct PendingSecret {
        name: String,
        config_path: String,
        plaintext: String,
        placement: String,
        header_key: Option<String>,
    }
    let mut pending: Vec<PendingSecret> = Vec::new();
    for (key, value) in &parsed.credential_values {
        let field = field_defs
            .iter()
            .find(|field| field.get("key").and_then(Value::as_str) == Some(key.as_str()));
        let config_path = field
            .and_then(|field| field.get("key").and_then(Value::as_str))
            .map(|field_key| format!("credentials.{field_key}"))
            .unwrap_or_else(|| format!("credentials.{key}"));
        let placement = field
            .and_then(|field| field.get("keyPlacement"))
            .and_then(|placement| placement.get("location"))
            .and_then(Value::as_str)
            .unwrap_or("header")
            .to_owned();
        pending.push(PendingSecret {
            name: key.clone(),
            config_path,
            plaintext: value.clone(),
            placement: placement.clone(),
            header_key: if placement == "header" {
                Some(key.clone())
            } else {
                None
            },
        });
    }
    if let Some(extracted) = &url_secret {
        pending.push(PendingSecret {
            name: "remote.url".to_owned(),
            config_path: "url".to_owned(),
            plaintext: extracted.clone(),
            placement: "url".to_owned(),
            header_key: None,
        });
    }
    let mut secret_refs: Vec<Value> = Vec::new();
    let mut header_refs: Vec<Value> = Vec::new();
    let mut grant_secret_refs: Vec<paperclip_db::SecretRef> = Vec::new();
    for item in &pending {
        let ciphertext = provider
            .encrypt(&company_id.to_string(), &item.plaintext)
            .map_err(|err| ApiError::internal(err.to_string()))?;
        let secret_id = state
            .store
            .create_secret(
                company_id,
                &item.name,
                "company",
                &ciphertext,
                Some(&viewer_id),
            )
            .await
            .map_err(ApiError::from)?;
        grant_secret_refs.push(paperclip_db::SecretRef {
            secret_id,
            config_path: item.config_path.clone(),
            version_selector: Some("latest".to_owned()),
            required: None,
            label: None,
            projection_class: None,
            projection_allowlist_key: None,
        });
        let mut reference = json!({
            "secretId": secret_id.to_string(),
            "versionSelector": "latest",
            "configPath": item.config_path,
            "placement": item.placement,
        });
        if item.placement == "url" {
            reference["name"] = json!("remote.url");
            reference["key"] = json!("url");
        }
        if let Some(header_key) = &item.header_key {
            let mut header_ref = reference.clone();
            header_ref["name"] = json!(format!("headers.{header_key}"));
            header_ref["key"] = json!(header_key);
            header_refs.push(header_ref);
        }
        secret_refs.push(reference);
    }
    if let Some(client_secret) = &parsed.oauth_client_secret {
        // Stored without a credential ref (TS parity).
        let ciphertext = provider
            .encrypt(&company_id.to_string(), client_secret)
            .map_err(|err| ApiError::internal(err.to_string()))?;
        state
            .store
            .create_secret(
                company_id,
                "oauth.client_secret",
                "company",
                &ciphertext,
                Some(&viewer_id),
            )
            .await
            .map_err(ApiError::from)?;
    }

    // Name uniquification against existing company records.
    let base_name = parsed
        .name
        .clone()
        .or_else(|| {
            app_def
                .as_ref()
                .and_then(|def| def.get("name").and_then(Value::as_str).map(str::to_owned))
        })
        .or_else(|| {
            config
                .get("url")
                .and_then(Value::as_str)
                .and_then(|url| reqwest::Url::parse(url).ok())
                .and_then(|url| url.host_str().map(str::to_owned))
        })
        .unwrap_or_else(|| "Connection".to_owned());
    let taken: HashSet<String> = {
        let mut names = HashSet::new();
        if let Ok(apps) = state.store.list_tool_applications(company_id).await {
            names.extend(apps.into_iter().map(|app| app.name));
        }
        if let Ok(conns) = state.store.list_tool_connections(company_id).await {
            names.extend(conns.into_iter().map(|conn| conn.name));
        }
        names
    };
    let retained_name = retained.as_ref().map(|row| row.name.clone());
    let mut final_name = base_name.clone();
    if retained_name.as_deref() != Some(final_name.as_str()) {
        let mut suffix = 2usize;
        while taken.contains(&final_name) {
            final_name = format!("{base_name} ({suffix})");
            suffix += 1;
        }
    }

    // Application row (draft), unless supplied/retained.
    let (application_row, connection_row): (paperclip_db::ToolApplicationRow, ToolConnectionRow) =
        if let Some(row) = &retained {
            let app = state
                .store
                .get_tool_application(company_id, row.application_id)
                .await?
                .ok_or_else(|| ApiError::not_found("Application not found"))?;
            let patch = paperclip_db::ToolConnectionPatch {
                name: Some(final_name.clone()),
                status: Some("draft".to_owned()),
                enabled: Some(false),
                agent_instructions: parsed.agent_instructions.clone().map(Some),
                config: Some(
                    serde_json::to_string(&Value::Object(config.clone())).unwrap_or_default(),
                ),
                transport_config: Some(
                    serde_json::to_string(&Value::Object(config.clone())).unwrap_or_default(),
                ),
                credential_refs: Some(serde_json::to_string(&header_refs).unwrap_or_default()),
                credential_secret_refs: Some(
                    serde_json::to_string(&secret_refs).unwrap_or_default(),
                ),
                credential_policy: Some(match effective_kind.as_str() {
                    "user" => "per_user".to_owned(),
                    "agent" => "per_agent".to_owned(),
                    _ => "shared".to_owned(),
                }),
            };
            let updated = state
                .store
                .update_tool_connection(company_id, row.id, &patch)
                .await?
                .ok_or_else(|| ApiError::not_found("Tool connection not found"))?;
            (app, updated)
        } else {
            let app_row = if let Some(app_id) = existing_app_id {
                state
                    .store
                    .get_tool_application(company_id, app_id)
                    .await?
                    .ok_or_else(|| ApiError::not_found("Application not found"))?
            } else {
                let slug_for_key = parsed
                    .gallery_key
                    .clone()
                    .unwrap_or_else(|| "link".to_owned());
                let metadata = if parsed.gallery_key.is_some() {
                    json!({"sourceTemplateKey": slug_for_key, "galleryKey": slug_for_key})
                } else {
                    json!({"source": "link"})
                };
                state
                    .store
                    .create_tool_application(
                        company_id,
                        &paperclip_db::NewToolApplicationFull {
                            application_key: Some(format!(
                                "app-gallery:{slug_for_key}:{}",
                                Uuid::now_v7()
                            )),
                            name: final_name.clone(),
                            type_: transport_to_app_type(&transport).to_owned(),
                            status: "draft".to_owned(),
                            description: app_def.as_ref().and_then(|def| {
                                def.get("description")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned)
                            }),
                            plugin_id: app_def.as_ref().and_then(|def| {
                                def.get("plugin")
                                    .and_then(|plugin| plugin.get("pluginKey"))
                                    .and_then(Value::as_str)
                                    .map(str::to_owned)
                            }),
                            owner_agent_id: subject_agent,
                            owner_user_id: if effective_kind == "user" {
                                Some(viewer_id.clone())
                            } else {
                                None
                            },
                            metadata: metadata.to_string(),
                        },
                    )
                    .await
                    .map_err(ApiError::from)?
            };
            let ownership = method
                .get("ownershipModes")
                .and_then(Value::as_array)
                .and_then(|modes| modes.first())
                .and_then(Value::as_str)
                .unwrap_or("customer")
                .to_owned();
            let conn_secret_refs_json = if effective_kind == "organization" {
                serde_json::to_string(&secret_refs).unwrap_or_default()
            } else {
                "[]".to_owned()
            };
            let created = state
                .store
                .create_tool_connection(
                    company_id,
                    &paperclip_db::NewToolConnection {
                        id: Uuid::now_v7(),
                        application_id: app_row.id,
                        application_to_create: None,
                        name: final_name.clone(),
                        uid: format!("conn/{}", Uuid::now_v7()),
                        connection_kind: "managed".to_owned(),
                        connection_purpose: "tool".to_owned(),
                        ownership,
                        transport: transport.clone(),
                        auth_kind: method_auth.clone(),
                        credential_policy: match effective_kind.as_str() {
                            "user" => "per_user".to_owned(),
                            "agent" => "per_agent".to_owned(),
                            _ => "shared".to_owned(),
                        },
                        status: "draft".to_owned(),
                        enabled: false,
                        agent_instructions: parsed.agent_instructions.clone(),
                        config: serde_json::to_string(&Value::Object(config.clone()))
                            .unwrap_or_default(),
                        transport_config: serde_json::to_string(&Value::Object(config.clone()))
                            .unwrap_or_default(),
                        credential_refs: serde_json::to_string(&header_refs).unwrap_or_default(),
                        credential_secret_refs: conn_secret_refs_json,
                        created_by_agent_id: None,
                        created_by_user_id: Some(viewer_id.clone()),
                    },
                )
                .await
                .map_err(ApiError::from)?;
            (app_row, created)
        };

    // Grants (deferred for OAuth user grants — callback creates).
    let mut grant_refs_for_bindings: Vec<paperclip_db::SecretRef> = Vec::new();
    let grant_row = if effective_kind == "user" && !secret_refs.is_empty() {
        grant_refs_for_bindings = std::mem::take(&mut grant_secret_refs);
        Some(
            state
                .store
                .insert_connection_grant(
                    company_id,
                    connection_row.id,
                    "user",
                    Some(&viewer_id),
                    None,
                    "{}",
                    &serde_json::to_string(&secret_refs).unwrap_or_default(),
                    false,
                    Some(&viewer_id),
                    None,
                    &rfc3339_now(),
                )
                .await
                .map_err(ApiError::from)?,
        )
    } else if effective_kind == "agent" && !is_oauth_method {
        grant_refs_for_bindings = std::mem::take(&mut grant_secret_refs);
        Some(
            state
                .store
                .insert_connection_grant(
                    company_id,
                    connection_row.id,
                    "agent",
                    None,
                    subject_agent.map(|id| id.to_string()).as_deref(),
                    "{}",
                    &serde_json::to_string(&secret_refs).unwrap_or_default(),
                    false,
                    Some(&viewer_id),
                    None,
                    &rfc3339_now(),
                )
                .await
                .map_err(ApiError::from)?,
        )
    } else if effective_kind == "organization" {
        grant_refs_for_bindings = std::mem::take(&mut grant_secret_refs);
        Some(
            state
                .store
                .insert_connection_grant(
                    company_id,
                    connection_row.id,
                    "organization",
                    None,
                    None,
                    "{}",
                    &serde_json::to_string(&secret_refs).unwrap_or_default(),
                    false,
                    Some(&viewer_id),
                    None,
                    &rfc3339_now(),
                )
                .await
                .map_err(ApiError::from)?,
        )
    } else {
        None
    };
    if let Some(grant) = &grant_row {
        state
            .store
            .log_activity(
                company_id,
                "user",
                &viewer_id,
                "connection_grant.created",
                "connection_grant",
                &grant.id,
                None,
                None,
                &json!({"grantId": grant.id, "kind": grant.kind, "isDefault": false}),
            )
            .await
            .map_err(ApiError::from)?;
    }
    // Credential bindings sync (best-effort over the partial
    // substrate — plan OD-9 note).
    let _ = state
        .store
        .apply_connection_credential_bindings(
            company_id,
            connection_row.id,
            &grant_refs_for_bindings,
        )
        .await;

    // Short-circuits and health/catalog/oauth.
    let mut catalog_entries: Vec<Value> = Vec::new();
    let mut auth_challenge: Option<Value> = None;
    if parsed.save_draft {
        // Draft-only: no health, no catalog, no auth start.
    } else if is_oauth_method {
        auth_challenge = Some(
            start_generic_oauth(
                &state,
                company_id,
                &connection_row,
                &method,
                &config,
                &parsed,
                &effective_kind,
                subject_agent,
                &viewer_id,
                &headers,
            )
            .await?,
        );
    } else if transport == "mcp_remote" {
        let url_text = config
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let endpoint = ssrf::guard_remote_endpoint(&url_text, allow_private).await?;
        match mcp_probe_tools(&endpoint, &[]).await? {
            ProbeOutcome::Tools { tools, .. } => {
                catalog_entries = insert_catalog_entries(
                    &state,
                    company_id,
                    &application_row,
                    &connection_row,
                    &tools,
                )
                .await?;
            }
            ProbeOutcome::AuthChallenge { .. } => {
                // Provider demands auth the method did not declare:
                // surface an oauth_manual challenge (TS health path).
                auth_challenge = Some(json!({
                    "kind": "oauth",
                    "startUrl": Value::Null,
                    "issuer": Value::Null,
                    "resource": Value::Null,
                    "registrationSource": Value::Null,
                    "manualClientRequired": true,
                    "manualClientReason": "The remote MCP endpoint requires OAuth authorization",
                }));
            }
        }
    } else {
        // REST health: one guarded GET; transport failures abort
        // with the draft already persisted (TS non-atomic shape).
        if let Some(url_text) = config.get("url").and_then(Value::as_str) {
            let endpoint = ssrf::guard_remote_endpoint(url_text, allow_private).await?;
            let client = ssrf::pinned_client(&endpoint)?;
            let (status, _headers, _bytes) = ssrf::guarded_request(
                &client,
                reqwest::Method::GET,
                &endpoint.url,
                &[],
                None,
                PROBE_CAP,
            )
            .await?;
            if status >= 500 {
                return Err(ApiError::internal(format!(
                    "Remote app returned HTTP {status}"
                )));
            }
        }
    }

    let read_only_ids: Vec<Value> = catalog_entries
        .iter()
        .filter(|entry| entry.get("isReadOnly") == Some(&Value::Bool(true)))
        .map(|entry| entry.get("id").cloned().unwrap_or(Value::Null))
        .collect();
    let change_ids: Vec<Value> = catalog_entries
        .iter()
        .filter(|entry| entry.get("isReadOnly") != Some(&Value::Bool(true)))
        .map(|entry| entry.get("id").cloned().unwrap_or(Value::Null))
        .collect();
    state
        .store
        .log_activity(
            company_id,
            "user",
            &viewer_id,
            "tool_app.connected",
            "tool_connection",
            &connection_row.id.to_string(),
            None,
            None,
            &json!({
                "galleryKey": parsed.gallery_key,
                "credentialSource": parsed.credential_source.clone().unwrap_or_else(|| "paperclip_vault".to_owned()),
                "link": parsed.link.as_deref().map(redact_link),
                "applicationId": application_row.id.to_string(),
                "catalogEntryCount": catalog_entries.len(),
                "readOnlyCount": read_only_ids.len(),
                "canMakeChangesCount": change_ids.len(),
            }),
        )
        .await
        .map_err(ApiError::from)?;
    let mut result = json!({
        "connectionId": connection_row.id.to_string(),
        "application": application_projection(&application_row),
        "connection": connection_projection(&connection_row),
        "catalog": catalog_entries,
        "actions": {"readOnly": read_only_ids, "canMakeChanges": change_ids},
        "suggestedDefaults": {},
    });
    if let Some(auth) = auth_challenge {
        result["auth"] = auth;
    }
    Ok((axum::http::StatusCode::CREATED, Json(result)).into_response())
}

/// Insert probed tools as catalog entries (W3-09 substrate).
pub(crate) async fn insert_catalog_entries(
    state: &AppState,
    company_id: Uuid,
    application: &paperclip_db::ToolApplicationRow,
    connection: &ToolConnectionRow,
    tools: &[Value],
) -> Result<Vec<Value>, ApiError> {
    let stamp = rfc3339_now();
    let mut rows: Vec<paperclip_db::ToolCatalogEntryRow> = Vec::new();
    for tool in tools {
        let name = tool
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if name.is_empty() {
            continue;
        }
        let annotations = tool
            .get("annotations")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let read_only = annotations.get("readOnlyHint").and_then(Value::as_bool) == Some(true);
        let destructive = annotations.get("destructiveHint").and_then(Value::as_bool) == Some(true);
        let input_schema = tool
            .get("inputSchema")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        rows.push(paperclip_db::ToolCatalogEntryRow {
            id: Uuid::now_v7(),
            company_id,
            application_id: Some(application.id),
            connection_id: connection.id,
            entry_kind: "tool".to_owned(),
            name: name.clone(),
            tool_name: name,
            title: tool.get("title").and_then(Value::as_str).map(str::to_owned),
            description: tool
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_owned),
            input_schema: input_schema.to_string(),
            output_schema: None,
            annotations: annotations.to_string(),
            ui_meta: None,
            icons: None,
            risk_level: if destructive {
                "S3".to_owned()
            } else if read_only {
                "S1".to_owned()
            } else {
                "S2".to_owned()
            },
            is_read_only: read_only,
            is_write: !read_only,
            is_destructive: destructive,
            status: "active".to_owned(),
            version: None,
            version_hash: String::new(),
            schema_hash: None,
            first_seen_at: stamp.clone(),
            last_seen_at: stamp.clone(),
            reviewed_at: None,
            reviewed_by_agent_id: None,
            reviewed_by_user_id: None,
            quarantined_at: None,
            quarantine_reason: None,
            created_at: stamp.clone(),
            updated_at: stamp.clone(),
        });
    }
    let ids: Vec<Uuid> = rows.iter().map(|row| row.id).collect();
    state
        .store
        .apply_catalog_chunk(&rows)
        .await
        .map_err(ApiError::from)?;
    Ok(ids
        .iter()
        .zip(rows.iter())
        .map(|(id, row)| {
            json!({
                "id": id.to_string(),
                "toolName": row.tool_name,
                "name": row.name,
                "isReadOnly": row.is_read_only,
            })
        })
        .collect())
}

/// Generic OAuth start for connect (plan OD-9): discovery from
/// method defaults or origin metadata, PKCE S256, state row
/// (0092 fields), manual-client fallback instead of throwing.
#[allow(clippy::too_many_arguments)]
async fn start_generic_oauth(
    state: &AppState,
    company_id: Uuid,
    connection: &ToolConnectionRow,
    method: &Value,
    config: &Map<String, Value>,
    parsed: &ConnectBody,
    effective_kind: &str,
    subject_agent: Option<Uuid>,
    viewer_id: &str,
    headers: &HeaderMap,
) -> Result<Value, ApiError> {
    let allow_private = ssrf::allow_private_for(&state.config);
    let defaults = method.get("defaults").cloned().unwrap_or_else(|| json!({}));
    let pick = |key: &str| -> Option<String> {
        config
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| defaults.get(key).and_then(Value::as_str).map(str::to_owned))
    };
    let mut authorization_endpoint = pick("authorizationEndpoint");
    let mut issuer = pick("issuer");
    let resource = config
        .get("url")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| pick("serverUrl"));
    if authorization_endpoint.is_none()
        && let Some(resource_url) = &resource
        && let Ok(parsed_url) = reqwest::Url::parse(resource_url)
    {
        // Origin metadata discovery (best-effort).
        let origin = format!(
            "{}://{}",
            parsed_url.scheme(),
            parsed_url.host_str().unwrap_or_default()
        );
        for candidate in [
            format!("{origin}/.well-known/oauth-authorization-server"),
            format!("{origin}/.well-known/openid-configuration"),
        ] {
            let mut attempts = Vec::new();
            if let Ok(Some(body)) =
                preflight_fetch(state, &candidate, &mut attempts, "oauth_metadata").await
            {
                authorization_endpoint = body
                    .get("authorization_endpoint")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or(authorization_endpoint);
                issuer = body
                    .get("issuer")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or(issuer);
                if authorization_endpoint.is_some() {
                    break;
                }
            }
        }
    }
    let client_id = parsed
        .oauth_client_id
        .clone()
        .or_else(|| pick("clientId"))
        .or_else(|| pick("oauthClientId"));
    let manual = |reason: &str, issuer: Option<String>| {
        json!({
            "kind": "oauth",
            "startUrl": Value::Null,
            "issuer": issuer,
            "resource": resource.clone(),
            "registrationSource": Value::Null,
            "manualClientRequired": true,
            "manualClientReason": reason,
        })
    };
    let Some(client_id) = client_id else {
        return Ok(manual(
            "Register an OAuth client for this provider, then paste its client ID to continue.",
            issuer,
        ));
    };
    let Some(authorization_endpoint) = authorization_endpoint else {
        return Ok(manual(
            "This provider did not advertise an OAuth authorization endpoint.",
            issuer,
        ));
    };
    let redirect_uri = oauth_callback_url(headers)
        .ok_or_else(|| ApiError::validation("OAuth redirect URI is not configured"))?;
    let verifier = random_token_hex(32);
    let challenge = pkce_challenge(&verifier);
    let state_raw = random_token_hex(24);
    let state_hash = crate::auth::sha256_hex(&state_raw);
    let provider = crate::services::secrets::global_provider(&state.config)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let verifier_enc = provider
        .encrypt(&company_id.to_string(), &verifier)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let scopes: Vec<String> = defaults
        .get("scopesHint")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let requested_scopes = if scopes.is_empty() {
        None
    } else {
        Some(scopes.join(" "))
    };
    let now = time::OffsetDateTime::now_utc();
    let expires = (now + time::Duration::minutes(10))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let created = now
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    state
        .store
        .delete_expired_tool_oauth_states(company_id, viewer_id, &created)
        .await
        .map_err(ApiError::from)?;
    state
        .store
        .insert_tool_oauth_state(&paperclip_db::NewToolOauthState {
            state_hash: state_hash.clone(),
            company_id,
            connection_id: connection.id,
            code_verifier_enc: verifier_enc,
            client_id: client_id.clone(),
            redirect_uri: redirect_uri.clone(),
            credential_policy: connection.credential_policy.clone(),
            created_by_user_id: viewer_id.to_owned(),
            session_id: format!("connect:{}", Uuid::now_v7()),
            subject_user_id: if effective_kind == "user" {
                Some(viewer_id.to_owned())
            } else {
                None
            },
            subject_agent_id: subject_agent.map(|id| id.to_string()),
            return_to: None,
            issue_id: None,
            interaction_id: None,
            requested_scopes: requested_scopes.clone(),
            expires_at: expires,
            created_at: created,
        })
        .await
        .map_err(ApiError::from)?;
    let mut query: Vec<(String, String)> = vec![
        ("response_type".to_owned(), "code".to_owned()),
        ("client_id".to_owned(), client_id),
        ("redirect_uri".to_owned(), redirect_uri),
        ("code_challenge".to_owned(), challenge),
        ("code_challenge_method".to_owned(), "S256".to_owned()),
        ("state".to_owned(), state_raw),
    ];
    if let Some(scopes_text) = &requested_scopes {
        query.push(("scope".to_owned(), scopes_text.clone()));
    }
    if let Some(resource_url) = &resource {
        query.push(("resource".to_owned(), resource_url.clone()));
    }
    let mut start = authorization_endpoint.clone();
    let separator = if start.contains('?') { '&' } else { '?' };
    start.push(separator);
    let encoded: Vec<String> = query
        .iter()
        .map(|(key, value)| {
            format!(
                "{}={}",
                urlencoding_component(key),
                urlencoding_component(value)
            )
        })
        .collect();
    start.push_str(&encoded.join("&"));
    let _ = allow_private;
    Ok(json!({
        "kind": "oauth",
        "startUrl": start,
        "issuer": issuer,
        "resource": resource,
        "registrationSource": Value::Null,
    }))
}

pub(crate) fn urlencoding_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use paperclip_db::Store;

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-w308-route-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn local_state() -> AppState {
        let store = Store::connect_memory().await.expect("memory store");
        AppState::new(store, local_config())
    }

    async fn seed_company(state: &AppState, prefix: &str) -> Uuid {
        state
            .store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .expect("company")
            .id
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

    async fn respond(result: Result<Response, ApiError>) -> (axum::http::StatusCode, Value) {
        let response = match result {
            Ok(response) => response,
            Err(error) => error.into_response(),
        };
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn host_header() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::HOST,
            axum::http::header::HeaderValue::from_static("127.0.0.1:3100"),
        );
        headers
    }

    fn slugs(body: &Value) -> Vec<String> {
        body["apps"]
            .as_array()
            .expect("apps array")
            .iter()
            .filter_map(|app| app.get("slug").and_then(Value::as_str).map(str::to_owned))
            .collect()
    }

    /// Tiny loopback HTTP stub: handler maps request body text to
    /// (status, extra headers, response body).
    async fn spawn_stub<F>(handler: F) -> u16
    where
        F: Fn(&str) -> (u16, Vec<(String, String)>, String) + Send + Sync + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub");
        let port = listener.local_addr().expect("addr").port();
        let handler = std::sync::Arc::new(handler);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let handler = handler.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
                    let mut buf = vec![0u8; 65536];
                    let mut received: Vec<u8> = Vec::new();
                    loop {
                        match tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            stream.read(&mut buf),
                        )
                        .await
                        {
                            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                            Ok(Ok(n)) => {
                                received.extend_from_slice(&buf[..n]);
                                let text = String::from_utf8_lossy(&received);
                                if let Some(idx) = text.find("\r\n\r\n") {
                                    let head = &text[..idx];
                                    let body_len: usize = head
                                        .lines()
                                        .find_map(|line| {
                                            line.to_lowercase()
                                                .strip_prefix("content-length:")
                                                .and_then(|value| value.trim().parse().ok())
                                        })
                                        .unwrap_or(0);
                                    if received.len() >= idx + 4 + body_len {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    let text = String::from_utf8_lossy(&received).into_owned();
                    let body_text = text.split("\r\n\r\n").nth(1).unwrap_or_default().to_owned();
                    let (status, extra, payload) = handler(&body_text);
                    let mut response = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                        payload.len()
                    );
                    for (name, value) in &extra {
                        response.push_str(&format!("{name}: {value}\r\n"));
                    }
                    response.push_str("\r\n");
                    response.push_str(&payload);
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        port
    }

    #[tokio::test]
    async fn gallery_filters_and_capabilities() {
        let state = local_state().await;
        let cid = seed_company(&state, "W308A").await;
        let owner = member_with_role(&state, cid, "owner", "OwnerW308").await;
        let member = member_with_role(&state, cid, "member", "MemberW308").await;

        let (status, body) = respond(
            gallery_handler(
                State(state.clone()),
                session_board(owner, vec![cid]),
                host_header(),
                Path(cid.to_string()),
            )
            .await,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        let found = slugs(&body);
        assert!(found.contains(&"github".to_owned()), "github present");
        assert!(!found.contains(&"monday".to_owned()), "hidden slug absent");
        assert!(
            !found.contains(&"paperclip-notebook".to_owned()),
            "experimental app absent without flag"
        );
        assert!(
            !found.contains(&"mem0".to_owned()),
            "memory connector absent"
        );
        assert_eq!(body["capabilities"]["canCreateOrganizationGrant"], true);
        assert_eq!(body["capabilities"]["organizationGrantReason"], Value::Null);
        assert!(body.get("oauthCallbackUrl").is_some(), "{body}");

        let (status, body) = respond(
            gallery_handler(
                State(state.clone()),
                session_board(member, vec![cid]),
                host_header(),
                Path(cid.to_string()),
            )
            .await,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["capabilities"]["canCreateOrganizationGrant"], false);
        assert_eq!(
            body["capabilities"]["organizationGrantReason"],
            "Only a company owner, administrator, or connection manager can share this credential with the organization."
        );
        assert_eq!(
            body["capabilities"]["companyInstallReason"],
            "Only someone who can configure this connection can choose this."
        );
    }

    #[tokio::test]
    async fn preflight_gates() {
        let state = local_state().await;
        let cid = seed_company(&state, "W308B").await;
        let owner = member_with_role(&state, cid, "owner", "OwnerW308B").await;
        let call = |state: &AppState, slug: &'static str, owner: Uuid, cid: Uuid| {
            let state = state.clone();
            async move {
                respond(
                    preflight_handler(
                        State(state),
                        session_board(owner, vec![cid]),
                        Path((cid.to_string(), slug.to_owned())),
                        Query(PreflightQuery::default()),
                    )
                    .await,
                )
                .await
            }
        };
        let (status, body) = call(&state, "no-such-app-w308", owner, cid).await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "App not found");

        let (status, body) = call(&state, "paperclip-notebook", owner, cid).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{body}");
        assert!(
            body["error"]
                .as_str()
                .expect("error")
                .contains("unavailable"),
            "{body}"
        );

        // zapier generated-url: auth none, no serverUrl default → 422.
        let (status, body) = call(&state, "zapier", owner, cid).await;
        assert_eq!(
            status,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "{body}"
        );
        assert_eq!(
            body["error"],
            "This app method does not use a hosted remote MCP endpoint"
        );
    }

    #[tokio::test]
    async fn probe_modern_stub_and_ssrf() {
        let port = spawn_stub(|body: &str| {
            if body.contains("server/discover") {
                (
                    200,
                    vec![],
                    json!({"jsonrpc": "2.0", "id": "paperclip-discover", "result": {"supportedVersions": ["2026-07-28"]}}).to_string(),
                )
            } else if body.contains("tools/list") {
                (
                    200,
                    vec![],
                    json!({"jsonrpc": "2.0", "id": "paperclip-catalog-refresh", "result": {"tools": [{"name": "a"}, {"name": "b"}]}}).to_string(),
                )
            } else {
                (404, vec![], "{}".to_owned())
            }
        })
        .await;
        let state = local_state().await;
        let cid = seed_company(&state, "W308C").await;
        let owner = member_with_role(&state, cid, "owner", "OwnerW308C").await;
        let link = format!("http://127.0.0.1:{port}/mcp");
        let (status, body) = respond(
            probe_handler(
                State(state.clone()),
                session_board(owner, vec![cid]),
                host_header(),
                Path(cid.to_string()),
                Some(Json(json!({"link": link}))),
            )
            .await,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["detectedAuth"], "none");
        assert_eq!(body["toolCount"], 2);

        // Link-local always denied (even in local mode).
        let (status, body) = respond(
            probe_handler(
                State(state.clone()),
                session_board(owner, vec![cid]),
                host_header(),
                Path(cid.to_string()),
                Some(Json(
                    json!({"link": "http://169.254.169.254/latest/meta-data"}),
                )),
            )
            .await,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
    }

    #[tokio::test]
    async fn import_preview_redacts_and_branches() {
        let state = local_state().await;
        let cid = seed_company(&state, "W308D").await;
        let owner = member_with_role(&state, cid, "owner", "OwnerW308D").await;
        let call = |state: &AppState, owner: Uuid, cid: Uuid, body: Value| {
            let state = state.clone();
            async move {
                respond(
                    import_json_handler(
                        State(state),
                        session_board(owner, vec![cid]),
                        Path(cid.to_string()),
                        Some(Json(body)),
                    )
                    .await,
                )
                .await
            }
        };
        let (status, body) = call(
            &state,
            owner,
            cid,
            json!({"mcpJson": {"mcpServers": {"secure": {"url": "https://secure.example/mcp", "headers": {"Authorization": "Bearer raw-token", "X-API-Key": "raw-key"}}}}}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        let rendered = body.to_string();
        assert!(!rendered.contains("raw-token"), "header value leaked");
        assert!(!rendered.contains("raw-key"), "header value leaked");
        let draft = &body["drafts"][0];
        assert_eq!(draft["transport"], "mcp_remote");
        assert_eq!(draft["config"]["url"], "https://secure.example/mcp");
        assert_eq!(
            draft["credentialFields"][0]["configPath"],
            "headers.Authorization"
        );
        assert_eq!(
            draft["credentialFields"][1]["configPath"],
            "headers.X-API-Key"
        );
        assert_eq!(draft["credentialFields"][0]["required"], true);

        let (status, body) = call(
            &state,
            owner,
            cid,
            json!({"mcpJson": {"mcpServers": {"local1": {"command": "node", "args": ["srv.js"]}}}}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["drafts"][0]["transport"], "local_stdio");
        assert_eq!(body["drafts"][0]["config"]["importedCommand"], "node");

        let (status, body) = call(&state, owner, cid, json!({"mcpJson": "{broken"})).await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "mcp.json must be valid JSON");
        let (status, body) = call(&state, owner, cid, json!({"mcpJson": {"mcpServers": {}}})).await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "mcp.json must include an mcpServers object");
    }

    #[tokio::test]
    async fn connect_save_draft_org_gate_and_name_dedup() {
        let state = local_state().await;
        let cid = seed_company(&state, "W308E").await;
        let owner = member_with_role(&state, cid, "owner", "OwnerW308E").await;
        let member = member_with_role(&state, cid, "member", "MemberW308E").await;
        let call = |state: &AppState, actor_user: Uuid, body: Value| {
            let state = state.clone();
            async move {
                respond(
                    connect_handler(
                        State(state),
                        session_board(actor_user, vec![cid]),
                        host_header(),
                        Path(cid.to_string()),
                        Some(Json(body)),
                    )
                    .await,
                )
                .await
            }
        };
        // Plain member + organization grant → 403 verbatim.
        let (status, body) = call(
            &state,
            member,
            json!({"link": "https://example.com/mcp?token=tok-123", "name": "Mine"}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "Only a company owner, administrator, or connection manager can share this credential with the organization."
        );

        // Owner saveDraft connect: token extracted to secret, config sanitized.
        let (status, body) = call(
            &state,
            owner,
            json!({"link": "https://example.com/mcp?token=tok-123&region=us", "name": "Mine", "saveDraft": true}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
        assert!(
            !body.to_string().contains("tok-123"),
            "token leaked: {body}"
        );
        assert_eq!(body["connection"]["status"], "draft");
        assert_eq!(
            body["connection"]["config"]["url"],
            "https://example.com/mcp?region=us"
        );
        let refs = body["connection"]["credentialSecretRefs"]
            .as_array()
            .expect("refs");
        assert_eq!(refs.len(), 1, "{body}");
        assert_eq!(refs[0]["placement"], "url");

        // Duplicate name gets (2).
        let (status, body) = call(
            &state,
            owner,
            json!({"link": "https://example.com/mcp", "name": "Mine", "saveDraft": true}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
        assert_eq!(body["connection"]["name"], "Mine (2)");
        assert_eq!(body["application"]["name"], "Mine (2)");
    }

    #[tokio::test]
    async fn connect_oauth_manual_fallback() {
        let port = spawn_stub(|_body: &str| (404, vec![], "{}".to_owned())).await;
        let state = local_state().await;
        let cid = seed_company(&state, "W308F").await;
        let owner = member_with_role(&state, cid, "owner", "OwnerW308F").await;
        let link = format!("http://127.0.0.1:{port}/mcp");
        let (status, body) = respond(
            connect_handler(
                State(state.clone()),
                session_board(owner, vec![cid]),
                host_header(),
                Path(cid.to_string()),
                Some(Json(json!({"link": link, "name": "Oauthy", "authMode": "oauth", "grantKind": "user"}))),
            )
            .await,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
        assert_eq!(body["auth"]["kind"], "oauth");
        assert_eq!(body["auth"]["manualClientRequired"], true);
        assert_eq!(body["auth"]["startUrl"], Value::Null);
    }
}
