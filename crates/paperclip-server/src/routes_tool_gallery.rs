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

use paperclip_db::{ConnectionGrantRow, ToolConnectionRow};

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::routes_cimd::resolve_base;
use crate::routes_github_oauth::rfc3339_now;
use crate::routes_tool_access_handoff::fixed_personal_identity;
use crate::routes_tool_catalog::{catalog_json, publish_catalog};
use crate::routes_tool_composio::refs_array;
use crate::routes_tool_connections::{AI_RECONNECT_ONLY, require_may_lead_elsewhere};
use crate::routes_tool_onboarding::{
    ResolvedField, descriptors_from_tools, is_remote_mcp_connector_method, method_fields,
    validate_agent_instructions,
};
use crate::services::app_connecting::{Asked, Wanted, address_field, saved_before, type_of};
use crate::services::app_setup;
use crate::services::tool_server_http::{NoResult, list_tools};
use crate::ssrf;

pub(crate) const ORG_GRANT_REASON: &str = "Only a company owner, administrator, or connection manager can share this credential with the organization.";
const COMPANY_INSTALL_REASON: &str =
    "Only someone who can configure this connection can choose this.";
const AGENT_GRANT_REASON: &str =
    "Only connection managers can authorize a dedicated agent identity";
/// They give everybody an address of their own.
const CONNECTORS: [&str; 4] = ["arcade", "composio", "executor", "zapier"];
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
/// unrestricted → true; inactive/viewer → false; else as
/// `manages_connections` says.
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
    let (user, role) = (&membership.user_id, membership.role.as_deref());
    crate::routes_access::manages_connections(&state.store, company_id, user, role).await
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

const PROBE_CAP: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ProbeOutcome {
    /// tools/list (or initialize-carried) tools confirmed.
    Tools {
        tools: Vec<Value>,
        suggested_name: Option<String>,
    },
    /// It answered 401 or 403.
    AuthChallenge { status: u16 },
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

/// Asks a server for its tools (TS `probeMcpEndpoint`).
pub(crate) async fn mcp_probe_tools(
    endpoint: &ssrf::GuardedEndpoint,
    extra_headers: &[(String, String)],
) -> Result<ProbeOutcome, ApiError> {
    let mut headers = reqwest::header::HeaderMap::new();
    for (name, value) in extra_headers {
        let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| ApiError::bad_request("A header has an invalid name"))?;
        let mut value = reqwest::header::HeaderValue::from_str(value)
            .map_err(|_| ApiError::bad_request("A header has an invalid value"))?;
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    let why = match list_tools(endpoint, &headers).await {
        Ok(offered) => {
            return Ok(ProbeOutcome::Tools {
                tools: offered.tools,
                suggested_name: offered.name.as_deref().and_then(sanitize_suggested_name),
            });
        }
        Err(why) => why,
    };
    let told = match why {
        NoResult::Status(status @ (401 | 403), _) => {
            return Ok(ProbeOutcome::AuthChallenge { status });
        }
        NoResult::NoJson | NoResult::Strange | NoResult::UnknownVersion => {
            return Err(probe_invalid());
        }
        NoResult::Status(status, _) => format!("Remote app returned HTTP {status}"),
        NoResult::TooLong => "The list of tools of the remote app is too long".to_owned(),
        NoResult::Said(..) => "The remote app could not list its tools".to_owned(),
        _ => "The remote app could not be reached".to_owned(),
    };
    Err(ApiError::detailed(
        axum::http::StatusCode::BAD_GATEWAY,
        told,
        "mcp_probe_failed",
        json!({ "code": "mcp_probe_failed" }),
    ))
}

fn probe_invalid() -> ApiError {
    ApiError::validation("Remote MCP endpoint did not return a valid MCP response")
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
        ProbeOutcome::AuthChallenge { .. } => {
            let www_auth = probe_www_authenticate(&endpoint).await;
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
            reqwest::header::HeaderValue::from_static("2026-07-28"),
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
    agent_instructions: Option<Value>,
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
    if auth_mode.is_some()
        && !gallery_key
            .as_deref()
            .is_none_or(|app| CONNECTORS.contains(&app))
    {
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
    let agent_instructions = match object.get("agentInstructions") {
        None | Some(Value::Null) => None,
        Some(given) => Some(validate_agent_instructions(given)?),
    };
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

/// So many random bytes, as they can stand in an address.
pub(crate) fn random_token(bytes: usize) -> Result<String, ApiError> {
    use base64::Engine as _;
    let mut raw = vec![0u8; bytes];
    getrandom::fill(&mut raw).map_err(|err| ApiError::internal(err.to_string()))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw))
}

pub(crate) fn pkce_challenge(verifier: &str) -> String {
    use base64::Engine as _;
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

/// The app that is connected and in which way. A server that somebody only gave the
/// address of is no app.
async fn method_of(
    state: &AppState,
    parsed: &ConnectBody,
) -> Result<(Option<Value>, Value), ApiError> {
    let Some(gallery_key) = &parsed.gallery_key else {
        let auth = match parsed.auth_mode.as_deref() {
            Some("oauth") => "oauth",
            Some("bearer" | "custom_headers") => "api_key",
            _ => "none",
        };
        let method = json!({ "key": "paste-url", "transport": "mcp_remote", "auth": auth });
        return Ok((None, method));
    };
    let app = find_gallery_app(gallery_key);
    let app = app.filter(|app| app["availability"]["available"] != false);
    let app = app.ok_or_else(|| ApiError::not_found("App not found"))?;
    let flags = experimental_flags(state).await;
    if let Some(feature) = app["experimentalFeatureKey"].as_str()
        && !flag_enabled(&flags, feature)
    {
        let name = app["name"].as_str().unwrap_or(gallery_key);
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
    let mut key = parsed.connection_method_key.as_deref();
    if key.is_none()
        && gallery_key == "google-sheets"
        && parsed.config_values.contains_key("allowedSpreadsheetIds")
    {
        // Older pages do not say which.
        key = Some("local");
    }
    let method = resolve_method(&app, key).cloned().ok_or_else(|| {
        ApiError::validation("This app does not have an available connection method")
    })?;
    if parsed.save_draft && method["transport"] != "mcp_remote" {
        return Err(ApiError::bad_request("Validation error"));
    }
    Ok((Some(app), method))
}

/// A connection that is set up again stays with its app, and so does one that is
/// added to an app.
fn check_same_app(
    application: &paperclip_db::ToolApplicationRow,
    before: Option<&ToolConnectionRow>,
    app: Option<&Value>,
    transport: &str,
) -> Result<(), ApiError> {
    let read = |text: &str| serde_json::from_str(text).unwrap_or(Value::Null);
    let mut told = before.map_or_else(Vec::new, |before| {
        vec![read(&before.config), read(&before.transport_config)]
    });
    told.push(read(&application.metadata));
    let slug = told
        .iter()
        .find_map(|one| one["sourceTemplateKey"].as_str());
    let is_same = application.type_ == type_of(transport)
        && before.is_none_or(|before| before.transport == transport)
        && (before.is_none() || slug == app.map(app_slug));
    match is_same {
        true => Ok(()),
        false => Err(ApiError::detailed(
            axum::http::StatusCode::CONFLICT,
            "This belongs to another app. Connect the app anew",
            "connection_transport_change_not_supported",
            json!({ "code": "connection_transport_change_not_supported" }),
        )),
    }
}

/// The agent whose own sign-in it is: the one that was named, or the one that it was
/// for before.
async fn agent_of(
    state: &AppState,
    company: Uuid,
    parsed: &ConnectBody,
    before: Option<&ToolConnectionRow>,
) -> Result<Uuid, ApiError> {
    let choose = || {
        ApiError::detailed(
            axum::http::StatusCode::BAD_REQUEST,
            "Choose the agent that uses this connection",
            "connection_subject_agent_required",
            json!({ "code": "connection_subject_agent_required" }),
        )
    };
    let mut named = None;
    if let Some(id) = &parsed.subject_agent_id {
        let id = Uuid::parse_str(id).map_err(|_| ApiError::bad_request("Validation error"))?;
        let agent = state.store.get_agent(id).await?;
        if agent.company_id != company {
            return Err(ApiError::not_found("Agent not found"));
        }
        named = Some(id);
    }
    let Some(before) = before else {
        return named.ok_or_else(choose);
    };
    let grants = state.store.list_tool_connection_grants(company, before.id);
    let mut grants = grants.await?;
    grants.retain(|one| one.kind == "agent" && one.status == "active");
    if let Some(named) = named {
        let is_of = |one: &ConnectionGrantRow| {
            let agent = one.subject_agent_id.as_deref();
            agent.and_then(|id| id.parse().ok()) == Some(named)
        };
        // A connection signs in one agent.
        return match grants.iter().all(is_of) {
            true => Ok(named),
            false => Err(ApiError::detailed(
                axum::http::StatusCode::CONFLICT,
                "This connection already belongs to another agent. Add a separate connection \
                 for this agent.",
                "connection_agent_identity_in_use",
                json!({ "code": "connection_agent_identity_in_use" }),
            )),
        };
    }
    let only = match &grants[..] {
        [only] => only.subject_agent_id.as_deref(),
        _ => None,
    };
    only.and_then(|id| id.parse().ok()).ok_or_else(choose)
}

fn auth_kind_of(parsed: &ConnectBody, method: &Value, is_connector: bool) -> String {
    let of_method = method["auth"].as_str().filter(|_| !is_connector);
    let of_method = of_method.filter(|_| parsed.gallery_key.is_some());
    let kind = match (of_method, parsed.auth_mode.as_deref()) {
        (Some(kind), _) => kind,
        (None, Some("oauth")) => "oauth",
        (None, _) if parsed.oauth_client_id.is_some() => "oauth",
        (None, Some("bearer" | "custom_headers")) => "api_key",
        (None, Some("none")) => "none",
        (None, _) if parsed.credential_values.is_empty() => "none",
        (None, _) => "api_key",
    };
    kind.to_owned()
}

/// What is kept of an app that everybody may see, and its whole address when that has
/// a key in it.
fn config_of(
    parsed: &ConnectBody,
    app: Option<&Value>,
    method: &Value,
    is_connector: bool,
    before: &Value,
    is_same_method: bool,
) -> Result<(Map<String, Value>, Option<String>), ApiError> {
    let mut config = Map::new();
    let mut set = |name: &str, value: Value| config.insert(name.to_owned(), value);
    let transport = method["transport"].as_str().unwrap_or("mcp_remote");
    let mut whole = None;
    let link = match &parsed.link {
        Some(link) => {
            let (public, secret) = app_setup::split_address(link)?;
            whole = secret;
            Some(public)
        }
        None => None,
    };
    for mark in ["agentAccessConfigured", "mcpAgentAccessConfigured"] {
        if before[mark] == true {
            set(mark, json!(true));
        }
    }
    let Some(app) = app else {
        set("url", json!(link.unwrap_or_default()));
        set("quarantineNewEntries", json!(false));
        set("unverifiedServer", json!(true));
        return Ok((config, whole));
    };
    let slug = app_slug(app);
    if is_connector {
        let kept = before["url"].as_str().filter(|_| is_same_method);
        let url = link
            .or_else(|| kept.map(str::to_owned))
            .or_else(|| method["defaults"]["serverUrl"].as_str().map(str::to_owned))
            .ok_or_else(|| ApiError::bad_request("Paste the address that the app made for you"))?;
        // The executor can run anywhere.
        if slug != "executor" && !app_setup::is_of_app(app, &url) {
            return Err(ApiError::bad_request(format!(
                "This is not an address of {}",
                app["name"].as_str().unwrap_or(slug)
            )));
        }
        set("url", json!(url));
        set(
            "mcpAuthMode",
            json!(parsed.auth_mode.as_deref().unwrap_or("auto")),
        );
        set("mcpSessionRequired", json!(true));
        let is_in_use =
            before["mcpPreserveAccess"] == true || before["agentAccessConfigured"] == true;
        set("mcpPreserveAccess", json!(is_in_use));
    } else if link.is_some() {
        return Err(ApiError::bad_request(
            "The address of this app is known already",
        ));
    } else if transport == "local_stdio" {
        // Everybody may see what is kept here.
        let sheets = "allowedSpreadsheetIds";
        if let Some(value) = parsed.config_values.get(sheets) {
            set(sheets, value.clone());
        }
        set("templateId", method["defaults"]["templateKey"].clone());
    } else {
        let given = match before["methodConfig"].as_object() {
            Some(before) if parsed.config_values.is_empty() && is_same_method => before,
            _ => &parsed.config_values,
        };
        let chosen = app_setup::choose(method, given)?;
        if let Some(url) = chosen.url {
            set("url", json!(url));
        }
        set("methodConfig", Value::Object(chosen.values));
    }
    if transport == "plugin" {
        set("settings", Value::Object(parsed.settings.clone()));
    }
    if method["defaults"]["mcpSessionRequired"] == true {
        set("mcpSessionRequired", json!(true));
    }
    set("sourceTemplateKey", json!(slug));
    set("connectionMethodKey", method["key"].clone());
    set("quarantineNewEntries", json!(app_setup::holds_back(app)));
    if slug == "posthog" {
        set("safeDefault", json!(true));
    }
    if slug == "telem" {
        // It says to it for whom something is looked up.
        let forward = [
            "company_id",
            "issue_id",
            "agent_id",
            "run_id",
            "project_id",
            "correlation_id",
        ];
        let policy = match &before["headerPolicy"] {
            Value::Object(policy) => Value::Object(policy.clone()),
            _ => json!({ "metadata": { "forward": forward } }),
        };
        set("headerPolicy", policy);
    }
    Ok((config, whole))
}

/// Whether new settings lead a connection to the same place in the same way. How its
/// tools are taken up is not about that.
fn leads_as_before(before: &Value, now: &Map<String, Value>) -> bool {
    let steering = [
        "url",
        "methodConfig",
        "templateId",
        "oauth",
        "settings",
        "headerPolicy",
        "sourceTemplateKey",
    ];
    let said = |value: Option<&Value>| match value {
        Some(Value::Object(all)) if all.is_empty() => Value::Null,
        Some(value) => value.clone(),
        None => Value::Null,
    };
    steering
        .iter()
        .all(|name| said(before.get(name)) == said(now.get(*name)))
}

/// Whether two keys are sent in the same place.
fn is_same_place(one: &ResolvedField, other: &ResolvedField) -> bool {
    let name = |field: &ResolvedField| field.key.as_ref().map(|key| key.to_ascii_lowercase());
    // Where a program finds them is told by more than this name.
    matches!(one.placement.as_deref(), Some("header" | "url"))
        && one.placement == other.placement
        && name(one) == name(other)
}

/// A name that no other app or connection of the company has.
async fn free_name(
    state: &AppState,
    company: Uuid,
    parsed: &ConnectBody,
    app: Option<&Value>,
    config: &Map<String, Value>,
) -> Result<String, ApiError> {
    let of_app = || app.and_then(|app| app["name"].as_str()).map(str::to_owned);
    let of_host = || {
        let url = reqwest::Url::parse(config.get("url")?.as_str()?).ok()?;
        url.host_str().map(str::to_owned)
    };
    let wanted = parsed.name.clone().or_else(of_app).or_else(of_host);
    let wanted = wanted.unwrap_or_else(|| "Connection".to_owned());
    let apps = state.store.list_tool_applications(company).await?;
    let connections = state.store.list_tool_connections(company).await?;
    let mut taken: HashSet<String> = apps.into_iter().map(|app| app.name).collect();
    taken.extend(connections.into_iter().map(|connection| connection.name));
    let mut name = wanted.clone();
    let mut number = 2usize;
    while taken.contains(&name) {
        name = format!("{wanted} ({number})");
        number += 1;
    }
    Ok(name)
}

/// Whether an app that has no tools of its own answers at all.
async fn look_at_app(state: &AppState, address: &str) -> Result<(), ApiError> {
    let endpoint =
        ssrf::guard_remote_endpoint(address, ssrf::allow_private_for(&state.config)).await?;
    let client = ssrf::pinned_client(&endpoint)?;
    let get = reqwest::Method::GET;
    let looked = ssrf::guarded_request(&client, get, &endpoint.url, &[], None, PROBE_CAP);
    let (status, ..) = looked.await?;
    if status >= 500 {
        return Err(ApiError::internal(format!(
            "Remote app returned HTTP {status}"
        )));
    }
    Ok(())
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
        if row.credential_source != "paperclip_vault" {
            return Err(ApiError::detailed(
                axum::http::StatusCode::CONFLICT,
                "Changing credential source requires a new app connection",
                "credential_source_migration_not_supported",
                json!({ "code": "credential_source_migration_not_supported" }),
            ));
        }
        // It is not for others to sign in on it, nor to say where it leads.
        let theirs = fixed_personal_identity(&state, company_id, &row).await?;
        if theirs.is_some_and(|person| person != viewer_id) {
            return Err(ApiError::forbidden(
                "Only the existing personal identity can reconnect this connection",
            ));
        }
        retained = Some(row);
    }
    let (app, method) = method_of(&state, &parsed).await?;
    let transport = method["transport"].as_str().unwrap_or("mcp_remote");
    let is_connector =
        is_remote_mcp_connector_method(app.as_ref().map(app_slug), method["key"].as_str());
    let of_app = match &retained {
        Some(row) => Some(row.application_id),
        None => parsed.application_id,
    };
    let application = match of_app {
        Some(id) => {
            let found = state.store.get_tool_application(company_id, id).await?;
            Some(found.ok_or_else(|| ApiError::not_found("Application not found"))?)
        }
        None => None,
    };
    if let Some(application) = &application {
        check_same_app(application, retained.as_ref(), app.as_ref(), transport)?;
    }

    // Whose sign-in it is.
    let kinds = method["grantKinds"].as_array();
    let kinds: Vec<_> = kinds
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let kind = match (&retained, parsed.grant_kind.as_deref(), &kinds[..]) {
        (Some(row), ..) => match row.credential_policy.as_str() {
            "per_agent" => "agent",
            "shared" => "organization",
            _ => "user",
        },
        (None, Some(kind), _) => kind,
        (None, None, [only]) => *only,
        _ => "organization",
    };
    if !kinds.is_empty() && !kinds.contains(&kind) {
        return Err(ApiError::bad_request(format!(
            "{} supports only {} credentials",
            app.as_ref()
                .and_then(|app| app["name"].as_str())
                .unwrap_or("This app"),
            kinds.join(" or ")
        )));
    }
    if kind != "user" && !is_manager_quiet(&state, &actor, company_id, &membership).await? {
        return Err(ApiError::forbidden(match kind {
            "agent" => AGENT_GRANT_REASON,
            _ => ORG_GRANT_REASON,
        }));
    }
    let subject_agent = match kind {
        "agent" => Some(agent_of(&state, company_id, &parsed, retained.as_ref()).await?),
        _ => None,
    };

    if let Some(link) = &parsed.link {
        assert_not_this_paperclip(&state, &headers, link)?;
    }

    // Where it leads, and what goes along.
    let before = retained.as_ref().map_or(Value::Null, |row| {
        serde_json::from_str(&row.config).unwrap_or(Value::Null)
    });
    let whose = (kind, viewer_id.as_str(), subject_agent);
    let auth_kind = auth_kind_of(&parsed, &method, is_connector);
    let is_same_method = app.is_some()
        && before["sourceTemplateKey"] == json!(app.as_ref().map(app_slug))
        && before["connectionMethodKey"] == method["key"];
    let (mut config, whole_address) = config_of(
        &parsed,
        app.as_ref(),
        &method,
        is_connector,
        &before,
        is_same_method,
    )?;
    let may_keep = is_same_method
        && (!is_connector
            || (config.get("url") == before.get("url")
                && retained
                    .as_ref()
                    .is_some_and(|row| row.auth_kind == auth_kind)));
    if let Some(client) = &parsed.oauth_client_id {
        let is_theirs = is_connector
            || (auth_kind == "oauth"
                && (app.is_none()
                    || (method["ownershipModes"].as_array())
                        .is_some_and(|modes| modes.contains(&json!("customer")))));
        if app.is_some() && !is_theirs {
            return Err(ApiError::bad_request(
                "This app does not accept customer-owned OAuth client credentials",
            ));
        }
        config.insert(
            "oauth".to_owned(),
            json!({
                "clientId": client.trim(),
                "clientRegistrationSource": "manual",
                "clientCompanyId": company_id.to_string(),
            }),
        );
    } else if may_keep && before["oauth"].is_object() {
        config.insert("oauth".to_owned(), before["oauth"].clone());
    }
    if transport == "mcp_remote" {
        let allow_private = ssrf::allow_private_for(&state.config);
        let address = config.get("url").and_then(Value::as_str).unwrap_or("");
        ssrf::guard_remote_endpoint(address, allow_private).await?;
    }
    if let Some(row) = &retained
        && !leads_as_before(&before, &config)
    {
        let mut refs = refs_array(&row.credential_refs);
        refs.extend(refs_array(&row.credential_secret_refs));
        require_may_lead_elsewhere(&state, &actor, row, &refs).await?;
    }

    // The keys that were typed in, and those that stay.
    let saved = match &retained {
        Some(row) if may_keep => saved_before(&state, row, whose).await?,
        _ => Vec::new(),
    };
    let saved_at = |path: &str| saved.iter().find(|one| one["configPath"] == path);
    let typed_at = |path: &str| {
        let short = path.strip_prefix("credentials.").unwrap_or(path);
        let typed = parsed.credential_values.iter();
        let mut typed = typed.filter(|(name, _)| name == path || name == short);
        typed.next().map(|(_, value)| value.clone())
    };
    let fields = match app.is_some() && !is_connector {
        true => method_fields(&method, transport),
        false => {
            let typed = parsed
                .credential_values
                .iter()
                .map(|(name, _)| name.as_str());
            let kept = saved.iter().filter_map(|one| one["configPath"].as_str());
            app_setup::link_fields(typed.chain(kept))?
        }
    };
    let (mut given, mut kept) = (Vec::new(), Vec::new());
    for field in fields {
        if let Some(value) = typed_at(&field.config_path) {
            given.push((field, value));
        } else if let Some(saved) = saved_at(&field.config_path) {
            kept.push((field, saved.clone()));
        } else if field.required && !parsed.save_draft {
            return Err(ApiError::bad_request(format!(
                "Missing credential value for {}",
                field.config_path
            )));
        }
    }
    if let Some(address) = whole_address {
        given.push((address_field(), address));
    } else if let Some(saved) = saved_at(app_setup::REMOTE_URL)
        && config.get("url") == before.get("url")
    {
        kept.push((address_field(), saved.clone()));
    }

    // A new key takes the place of whatever was sent under the same name.
    kept.retain(|(field, _)| !given.iter().any(|(new, _)| is_same_place(field, new)));
    if let Some(row) = &retained
        && app.is_none()
        && (row.status == "active"
            || (row.status == "draft" && before["mcpPreserveAccess"] == true))
    {
        // Who may use what was said already.
        let key = format!("app:{}", row.id);
        let saved = state
            .store
            .find_tool_profile_by_key(company_id, &key)
            .await?;
        if saved.is_some() {
            config.insert("mcpPreserveAccess".to_owned(), json!(true));
        }
    }

    let is_link = app.is_none() || is_connector;
    let name = match &retained {
        Some(row) => row.name.clone(),
        None => free_name(&state, company_id, &parsed, app.as_ref(), &config).await?,
    };
    let instructions = match (&parsed.agent_instructions, &retained) {
        (Some(given), _) => Some(given.clone()),
        (None, Some(_)) => None,
        (None, None) => app.as_ref().and_then(app_setup::instructions_of),
    };
    let mut wanted = Wanted {
        state: &state,
        company: company_id,
        person: &viewer_id,
        name,
        app: app.as_ref(),
        transport,
        auth_kind,
        kind,
        agent: subject_agent,
        before: retained.as_ref(),
        application,
        config,
        given,
        kept,
        client_secret: parsed.oauth_client_secret.clone(),
        instructions,
    };

    wanted.check_address().await?;

    // Is it there, and does it take the keys? Else nothing is saved.
    let is_minted = method["credentialMinter"].is_string();
    let mut tools = None;
    let mut must_sign_in = wanted.auth_kind == "oauth";
    if parsed.save_draft || is_minted || must_sign_in {
        must_sign_in &= !parsed.save_draft && !is_minted;
    } else if transport == "mcp_remote" {
        let is_open = matches!(parsed.auth_mode.as_deref(), None | Some("auto"));
        match wanted.ask().await? {
            Asked::Tools(found) => tools = Some(found),
            Asked::SignInFirst if is_link && is_open && wanted.has_no_keys() => {
                wanted.auth_kind = "oauth".to_owned();
                must_sign_in = true;
            }
            Asked::SignInFirst => {
                return Err(ApiError::detailed(
                    axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                    match wanted.has_no_keys() {
                        true => "The app wants a sign-in. Nothing was saved.",
                        false => "The app did not accept what you entered. Nothing was saved.",
                    },
                    "app_credentials_refused",
                    json!({ "code": "app_credentials_refused" }),
                ));
            }
        }
    } else if transport == "local_stdio" {
        let template = wanted.config.get("templateId").and_then(Value::as_str);
        let resolved = crate::routes_tool_stdio_templates::resolve_stdio_template(
            &state,
            company_id,
            template.unwrap_or(""),
        );
        tools = Some(resolved.await?.tools);
    } else if let Some(address) = wanted.config.get("url").and_then(Value::as_str) {
        look_at_app(&state, address).await?;
    }
    let is_public = tools.is_some() && wanted.has_no_keys();
    let (application_row, mut connection_row) = wanted.save(is_public).await?;
    if let Some(tools) = tools {
        connection_row = wanted.publish(&connection_row, tools).await?;
    }
    let entries = state
        .store
        .list_tool_catalog_entries(company_id, connection_row.id)
        .await?;
    let catalog_entries: Vec<Value> = entries.iter().map(catalog_json).collect();
    let mut auth_challenge: Option<Value> = None;
    if must_sign_in {
        auth_challenge = Some(
            start_generic_oauth(
                &state,
                company_id,
                &connection_row,
                &method,
                &wanted.config,
                &parsed,
                kind,
                subject_agent,
                &viewer_id,
                &headers,
            )
            .await?,
        );
    }
    let mut defaults = app_setup::suggested(app.as_ref(), &method);
    if let Some(agent) = subject_agent {
        defaults["access"] = json!({ "agentIds": [agent.to_string()] });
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
                "link": parsed.link.as_ref().and(wanted.config.get("url")),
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
        "suggestedDefaults": defaults,
    });
    if let Some(auth) = auth_challenge {
        result["auth"] = auth;
    }
    Ok((axum::http::StatusCode::CREATED, Json(result)).into_response())
}

/// Saves the tools that a connection was found to have, all of them for use.
pub(crate) async fn insert_catalog_entries(
    state: &AppState,
    connection: &ToolConnectionRow,
    tools: Vec<Value>,
) -> Result<Vec<Value>, ApiError> {
    // While something is set up, no tool waits to be looked at.
    let connection = ToolConnectionRow {
        status: "draft".to_owned(),
        ..connection.clone()
    };
    let found = descriptors_from_tools(tools);
    publish_catalog(state, &connection, found, &rfc3339_now()).await?;
    let entries = state
        .store
        .list_tool_catalog_entries(connection.company_id, connection.id)
        .await?;
    let shown = |row: &paperclip_db::ToolCatalogEntryRow| {
        json!({
            "id": row.id.to_string(),
            "toolName": row.tool_name,
            "name": row.name,
            "isReadOnly": row.is_read_only,
        })
    };
    Ok(entries.iter().map(shown).collect())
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
        .or_else(|| (config.get("oauth")?["clientId"].as_str()).map(str::to_owned))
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
    let verifier = random_token(32)?;
    let challenge = pkce_challenge(&verifier);
    let state_raw = random_token(24)?;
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
        assert_eq!(refs[0]["configPath"], "remote.url");
        assert_eq!(
            body["connection"]["credentialRefs"][0]["placement"], "url",
            "{body}"
        );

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
