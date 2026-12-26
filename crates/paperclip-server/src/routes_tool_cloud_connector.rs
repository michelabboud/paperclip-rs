//! W3-12 — Paperclip Cloud connector enrollment, cloud/paperclip-id
//! OAuth callback (claim redemption), Vercel Connect callback.
//!
//! Plan: `docs/plans/parity/w3-12-cloud-connector.md`. Enrollment state
//! is the instance file `instances/default/secrets/paperclip-cloud-
//! connector.json` (0700/0600, atomic rename; OD-1 file parity — TS has
//! no enrollments table). The broker client speaks signed EdDSA JWS to
//! fixed `/v1/connector/*` endpoints; claim responses are X25519-HKDF-
//! SHA256-A256GCM sealed envelopes opened via `cloud_crypto`.
//! Google-revocation durable queue is deferred (W3-12b, D2); Vercel
//! runtime mint-on-use is deferred (W3-12c, D8) — the callback mint
//! itself is implemented against the SDK-equivalent HTTP transport.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::OnceLock;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource, sha256_hex};
use crate::cloud_crypto::{b64url_decode, b64url_encode};
use crate::error::ApiError;
use crate::routes_github_oauth::rfc3339_now;
use crate::routes_tool_gallery::{
    Membership, board_membership, connection_projection, insert_catalog_entries, is_manager_quiet,
    oauth_callback_url, parse_company,
};
use crate::routes_tool_machine_signin::urandom_bytes;
use crate::ssrf;

const IDENTITY_VERSION: u64 = 1;
const ENROLLMENT_FILE: &str = "paperclip-cloud-connector.json";
const JWS_TYP: &str = "paperclip-cloud-connector-request+jwt";
const DEFAULT_BROKER: &str = "https://my.paperclip.app";

// ---------------------------------------------------------------------------
// Env resolution (TS connectorTarget / connectorEnvironment)
// ---------------------------------------------------------------------------

fn env_get(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

fn is_environment(value: &str) -> bool {
    matches!(value, "development" | "test" | "staging" | "production")
}

fn normalize_broker_origin(raw: &str) -> Result<String, ApiError> {
    let url = reqwest::Url::parse(raw.trim())
        .map_err(|_| ApiError::internal("Paperclip Cloud connector URL is invalid"))?;
    let host = url.host_str().unwrap_or_default();
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback_host(host)) {
        return Err(ApiError::validation(
            "Paperclip Cloud connector URL must use HTTPS",
        ));
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !(url.path() == "/" || url.path().is_empty())
    {
        return Err(ApiError::validation(
            "Paperclip Cloud connector URL must be an origin",
        ));
    }
    Ok(url.origin().ascii_serialization())
}

fn connector_environment(
    env_override: Option<&str>,
    fallback: Option<&str>,
    broker_base_url: &str,
) -> Result<String, ApiError> {
    let host = reqwest::Url::parse(broker_base_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_lowercase))
        .unwrap_or_default();
    let inferred = match host.as_str() {
        "my.paperclip.app" => "production",
        "my-staging.paperclip.app" => "staging",
        "test.paperclip.app" => "test",
        _ => "development",
    };
    let value = env_override
        .map(str::to_string)
        .or_else(|| fallback.map(str::to_string))
        .unwrap_or_else(|| inferred.to_string());
    if !is_environment(&value) {
        return Err(ApiError::internal(
            "Paperclip Cloud connector environment is invalid",
        ));
    }
    if (host == "my.paperclip.app" && value != "production")
        || (host == "test.paperclip.app" && value != "test")
        || (host == "my-staging.paperclip.app" && value != "staging")
    {
        return Err(ApiError::internal(
            "Paperclip Cloud connector broker and environment do not match",
        ));
    }
    Ok(value)
}

#[derive(Debug, Clone)]
struct ConnectorTarget {
    broker_base_url: String,
    environment: String,
}

fn connector_target(identity: Option<&Identity>) -> Result<ConnectorTarget, ApiError> {
    let broker_override = env_get("PAPERCLIP_CLOUD_CONNECTOR_BASE_URL");
    let broker_base_url = normalize_broker_origin(
        broker_override
            .as_deref()
            .or_else(|| identity.map(|i| i.broker_base_url.as_str()))
            .unwrap_or(DEFAULT_BROKER),
    )?;
    let environment = connector_environment(
        env_get("PAPERCLIP_CLOUD_CONNECTOR_ENVIRONMENT").as_deref(),
        if broker_override.is_some() {
            None
        } else {
            identity.map(|i| i.environment.as_str())
        },
        &broker_base_url,
    )?;
    Ok(ConnectorTarget {
        broker_base_url,
        environment,
    })
}

fn has_managed_override() -> bool {
    [
        "PAPERCLIP_CLOUD_CONNECTOR_INSTANCE_ID",
        "PAPERCLIP_CLOUD_CONNECTOR_SIGN_PRIVATE_KEY",
        "PAPERCLIP_CLOUD_CONNECTOR_SEAL_PRIVATE_KEY",
    ]
    .iter()
    .any(|k| env_get(k).is_some())
}

// ---------------------------------------------------------------------------
// Identity file (TS paperclip-cloud-connector-enrollment.ts)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct PendingEnrollment {
    enrollment_id: String,
    return_state: String,
    origin: String,
    expires_at: String,
    company_id: Option<String>,
    initiated_by: Option<String>,
    return_to: Option<String>,
}

#[derive(Debug, Clone)]
struct Identity {
    instance_id: String,
    environment: String,
    broker_base_url: String,
    sign_private_key: String,
    sign_public_key: String,
    seal_private_key: String,
    seal_public_key: String,
    status: String,
    origins: Vec<String>,
    pending: Option<PendingEnrollment>,
    enrolled_at: Option<String>,
}

fn identity_path(state: &AppState) -> PathBuf {
    state
        .config
        .paperclip_home
        .join("instances")
        .join("default")
        .join("secrets")
        .join(ENROLLMENT_FILE)
}

fn parse_identity(value: &Value) -> Option<Identity> {
    if value.get("version").and_then(Value::as_u64) != Some(IDENTITY_VERSION) {
        return None;
    }
    let instance_id = value.get("instanceId").and_then(Value::as_str)?;
    if !instance_id.starts_with("inst_") {
        return None;
    }
    let environment = value.get("environment").and_then(Value::as_str)?;
    if !is_environment(environment) {
        return None;
    }
    let status = value.get("status").and_then(Value::as_str)?;
    if !matches!(status, "unenrolled" | "pending" | "active") {
        return None;
    }
    let origins = value.get("origins").and_then(Value::as_array)?;
    if !origins.iter().all(|o| o.is_string()) {
        return None;
    }
    let pending = match value.get("pending") {
        None | Some(Value::Null) => None,
        Some(p) => Some(PendingEnrollment {
            enrollment_id: p.get("enrollmentId").and_then(Value::as_str)?.to_string(),
            return_state: p.get("returnState").and_then(Value::as_str)?.to_string(),
            origin: p.get("origin").and_then(Value::as_str)?.to_string(),
            expires_at: p.get("expiresAt").and_then(Value::as_str)?.to_string(),
            company_id: p
                .get("companyId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            initiated_by: p
                .get("initiatedBy")
                .and_then(Value::as_str)
                .map(str::to_owned),
            return_to: p.get("returnTo").and_then(Value::as_str).map(str::to_owned),
        }),
    };
    Some(Identity {
        instance_id: instance_id.to_string(),
        environment: environment.to_string(),
        broker_base_url: value
            .get("brokerBaseUrl")
            .and_then(Value::as_str)?
            .to_string(),
        sign_private_key: value
            .get("signPrivateKey")
            .and_then(Value::as_str)?
            .to_string(),
        sign_public_key: value
            .get("signPublicKey")
            .and_then(Value::as_str)?
            .to_string(),
        seal_private_key: value
            .get("sealPrivateKey")
            .and_then(Value::as_str)?
            .to_string(),
        seal_public_key: value
            .get("sealPublicKey")
            .and_then(Value::as_str)?
            .to_string(),
        status: status.to_string(),
        origins: origins
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        pending,
        enrolled_at: value
            .get("enrolledAt")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

fn load_identity(state: &AppState) -> Option<Identity> {
    let text = std::fs::read_to_string(identity_path(state)).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    parse_identity(&value)
}

fn identity_to_json(identity: &Identity) -> Value {
    let mut map = json!({
        "version": IDENTITY_VERSION,
        "instanceId": identity.instance_id,
        "environment": identity.environment,
        "brokerBaseUrl": identity.broker_base_url,
        "signPrivateKey": identity.sign_private_key,
        "signPublicKey": identity.sign_public_key,
        "sealPrivateKey": identity.seal_private_key,
        "sealPublicKey": identity.seal_public_key,
        "status": identity.status,
        "origins": identity.origins,
    });
    if let Some(p) = &identity.pending {
        let mut pending = json!({
            "enrollmentId": p.enrollment_id,
            "returnState": p.return_state,
            "origin": p.origin,
            "expiresAt": p.expires_at,
        });
        if let Some(c) = &p.company_id {
            pending["companyId"] = json!(c);
        }
        if let Some(i) = &p.initiated_by {
            pending["initiatedBy"] = json!(i);
        }
        if let Some(r) = &p.return_to {
            pending["returnTo"] = json!(r);
        }
        map["pending"] = pending;
    }
    if let Some(at) = &identity.enrolled_at {
        map["enrolledAt"] = json!(at);
    }
    map
}

fn save_identity(state: &AppState, identity: &Identity) -> Result<(), ApiError> {
    let file_path = identity_path(state);
    let directory = file_path.parent().expect("identity path has parent");
    std::fs::create_dir_all(directory)
        .map_err(|_| ApiError::internal("identity dir unavailable"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700));
    }
    let tmp_path = file_path.with_extension(format!("json.{}.tmp", std::process::id()));
    let body = format!(
        "{}\n",
        serde_json::to_string_pretty(&identity_to_json(identity)).unwrap_or_default()
    );
    std::fs::write(&tmp_path, body).map_err(|_| ApiError::internal("identity write failed"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp_path, &file_path)
        .map_err(|_| ApiError::internal("identity write failed"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn create_identity(state: &AppState) -> Result<Identity, ApiError> {
    let target = connector_target(None)?;
    let (sign_seed, sign_pub) = crate::cloud_crypto::generate_raw_keypair("ed25519")?;
    let (seal_seed, seal_pub) = crate::cloud_crypto::generate_raw_keypair("x25519")?;
    let identity = Identity {
        instance_id: format!("inst_{}", Uuid::now_v7()),
        environment: target.environment,
        broker_base_url: target.broker_base_url,
        sign_private_key: b64url_encode(&sign_seed),
        sign_public_key: b64url_encode(&sign_pub),
        seal_private_key: b64url_encode(&seal_seed),
        seal_public_key: b64url_encode(&seal_pub),
        status: "unenrolled".to_string(),
        origins: Vec::new(),
        pending: None,
        enrolled_at: None,
    };
    save_identity(state, &identity)?;
    Ok(identity)
}

fn identity_matches_target(identity: &Identity, target: &ConnectorTarget) -> bool {
    identity.broker_base_url == target.broker_base_url && identity.environment == target.environment
}

fn seed32(raw_b64url: &str) -> Result<[u8; 32], ApiError> {
    let bytes = b64url_decode(raw_b64url)?;
    if bytes.len() != 32 {
        return Err(ApiError::internal("bad stored key"));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

fn enrollment_mutation_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Local (unreconciled) enrollment status projection.
fn local_status(state: &AppState) -> Result<Value, ApiError> {
    if has_managed_override() {
        let target = connector_target(None)?;
        let managed_id = env_get("PAPERCLIP_CLOUD_CONNECTOR_INSTANCE_ID");
        let managed_sign = env_get("PAPERCLIP_CLOUD_CONNECTOR_SIGN_PRIVATE_KEY");
        let managed_seal = env_get("PAPERCLIP_CLOUD_CONNECTOR_SEAL_PRIVATE_KEY");
        let managed_env = env_get("PAPERCLIP_CLOUD_CONNECTOR_ENVIRONMENT");
        if managed_id.is_none()
            || managed_sign.is_none()
            || managed_seal.is_none()
            || managed_env.is_none()
        {
            return Ok(json!({
                "configured": false,
                "status": "misconfigured",
                "brokerBaseUrl": target.broker_base_url,
                "instanceId": null,
                "environment": target.environment,
                "origins": [],
            }));
        }
        return Ok(json!({
            "configured": true,
            "status": "active",
            "brokerBaseUrl": target.broker_base_url,
            "instanceId": managed_id,
            "environment": target.environment,
            "origins": [],
        }));
    }
    let identity = load_identity(state);
    let target = connector_target(identity.as_ref())?;
    let Some(identity) = identity else {
        return Ok(json!({
            "configured": false,
            "status": "not_configured",
            "brokerBaseUrl": target.broker_base_url,
            "instanceId": null,
            "environment": target.environment,
            "origins": [],
        }));
    };
    if !identity_matches_target(&identity, &target) {
        return Ok(json!({
            "configured": false,
            "status": "unverified",
            "brokerBaseUrl": target.broker_base_url,
            "instanceId": null,
            "environment": target.environment,
            "origins": [],
        }));
    }
    let mut out = json!({
        "configured": identity.status == "active",
        "status": identity.status,
        "brokerBaseUrl": identity.broker_base_url,
        "instanceId": identity.instance_id,
        "environment": identity.environment,
        "origins": identity.origins,
    });
    if let Some(p) = &identity.pending {
        out["verificationUrl"] = json!(format!(
            "{}/connections/enroll?id={}",
            identity.broker_base_url, p.enrollment_id
        ));
        out["expiresAt"] = json!(p.expires_at);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Connector config resolution for broker calls (TS resolveConnectorConfig)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct BrokerConfig {
    base_url: String,
    instance_id: String,
    environment: String,
    sign_seed: [u8; 32],
    seal_seed: [u8; 32],
}

fn broker_config(state: &AppState) -> Result<BrokerConfig, ApiError> {
    if has_managed_override() {
        let target = connector_target(None)?;
        let instance_id = env_get("PAPERCLIP_CLOUD_CONNECTOR_INSTANCE_ID").ok_or_else(|| {
            ApiError::validation("Paperclip Cloud connector configuration is incomplete")
        })?;
        let sign_raw = env_get("PAPERCLIP_CLOUD_CONNECTOR_SIGN_PRIVATE_KEY").ok_or_else(|| {
            ApiError::validation("Paperclip Cloud connector configuration is incomplete")
        })?;
        let seal_raw = env_get("PAPERCLIP_CLOUD_CONNECTOR_SEAL_PRIVATE_KEY").ok_or_else(|| {
            ApiError::validation("Paperclip Cloud connector configuration is incomplete")
        })?;
        // Managed keys arrive as raw base64url seeds (TS parity).
        return Ok(BrokerConfig {
            base_url: target.broker_base_url,
            instance_id,
            environment: target.environment,
            sign_seed: seed32(&sign_raw)?,
            seal_seed: seed32(&seal_raw)?,
        });
    }
    let identity = load_identity(state).ok_or_else(|| {
        ApiError::validation("Paperclip Cloud connector configuration is incomplete")
    })?;
    let target = connector_target(Some(&identity))?;
    if !identity_matches_target(&identity, &target) {
        return Err(ApiError::validation(
            "Paperclip Cloud connector configuration is incomplete",
        ));
    }
    Ok(BrokerConfig {
        base_url: target.broker_base_url,
        instance_id: identity.instance_id.clone(),
        environment: target.environment,
        sign_seed: seed32(&identity.sign_private_key)?,
        seal_seed: seed32(&identity.seal_private_key)?,
    })
}

// ---------------------------------------------------------------------------
// Broker client: signed JWS POSTs (TS paperclip-cloud-connector.ts call())
// ---------------------------------------------------------------------------

const BROKER_REJECTION_REASONS: &[&str] = &[
    "RETURN_ORIGIN_NOT_ENROLLED",
    "INVALID_RETURN_URI",
    "INVALID_REQUEST",
    "UNKNOWN_INSTANCE",
    "INSTANCE_APPROVAL_REQUIRED",
    "INSTANCE_SUSPENDED",
    "ENVIRONMENT_MISMATCH",
    "PROFILE_NOT_AVAILABLE",
    "PROFILE_NOT_ELIGIBLE",
    "REQUEST_EXPIRED",
    "REQUEST_REPLAYED",
    "SIGNATURE_REJECTED",
    "PROVIDER_CLOUD_ONLY",
    "PROVIDER_REAUTHORIZATION_REQUIRED",
];

#[derive(Debug)]
struct BrokerError {
    message: String,
    code: String,
    status: Option<u16>,
}

impl BrokerError {
    fn as_validation(&self) -> ApiError {
        ApiError::validation(self.message.clone())
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn sign_jws(claims: &Value, seed: &[u8; 32]) -> Result<String, ApiError> {
    let header = json!({"alg": "EdDSA", "typ": JWS_TYP});
    let input = format!(
        "{}.{}",
        b64url_encode(
            serde_json::to_string(&header)
                .unwrap_or_default()
                .as_bytes()
        ),
        b64url_encode(serde_json::to_string(claims).unwrap_or_default().as_bytes())
    );
    let sig = crate::cloud_crypto::ed25519_sign(seed, input.as_bytes())?;
    Ok(format!("{input}.{}", b64url_encode(&sig)))
}

async fn broker_post(
    state: &AppState,
    config: &BrokerConfig,
    endpoint_path: &str,
    claims: Value,
    secret_field: Option<(&str, &str)>,
) -> Result<Value, BrokerError> {
    let endpoint = format!("{}{endpoint_path}", config.base_url.trim_end_matches('/'));
    let mut payload = claims;
    if let Some((field, value)) = secret_field {
        let _ = field;
        let hash = Sha256::digest(value.as_bytes());
        payload["sh"] = json!(b64url_encode(&hash));
    }
    let request = sign_jws(&payload, &config.sign_seed).map_err(|e| BrokerError {
        message: e.to_string(),
        code: "CONNECTOR_CONFIG_INVALID".to_string(),
        status: None,
    })?;
    let mut body = json!({"request": request});
    if let Some((field, value)) = secret_field {
        body[field] = json!(value);
    }
    let allow_private = ssrf::allow_private_for(&state.config);
    let guarded = ssrf::guard_remote_endpoint(&endpoint, allow_private)
        .await
        .map_err(|e| BrokerError {
            message: e.to_string(),
            code: "CONNECTOR_UNAVAILABLE".into(),
            status: None,
        })?;
    let client = ssrf::pinned_client(&guarded).map_err(|e| BrokerError {
        message: e.to_string(),
        code: "CONNECTOR_UNAVAILABLE".into(),
        status: None,
    })?;
    let url = guarded.url.clone();
    let (status, _, raw) = ssrf::guarded_request(
        &client,
        reqwest::Method::POST,
        &url,
        &[
            (
                reqwest::header::HeaderName::from_static("content-type"),
                reqwest::header::HeaderValue::from_static("application/json"),
            ),
            (
                reqwest::header::HeaderName::from_static("accept"),
                reqwest::header::HeaderValue::from_static("application/json"),
            ),
        ],
        Some(body.to_string()),
        512 * 1024,
    )
    .await
    .map_err(|_| BrokerError {
        message: "Paperclip Cloud connector is unavailable".to_string(),
        code: "CONNECTOR_UNAVAILABLE".to_string(),
        status: None,
    })?;
    if !(200..300).contains(&status) {
        let parsed: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
        let reason_raw = parsed
            .get("error")
            .and_then(|e| e.get("reason"))
            .and_then(Value::as_str)
            .or_else(|| parsed.get("reason").and_then(Value::as_str))
            .unwrap_or("UNKNOWN_BROKER_ERROR");
        let reason = if BROKER_REJECTION_REASONS.contains(&reason_raw) {
            reason_raw
        } else {
            "UNKNOWN_BROKER_ERROR"
        };
        let operation = payload
            .get("op")
            .and_then(Value::as_str)
            .unwrap_or_default();
        return Err(BrokerError {
            message: format!(
                "Paperclip Cloud connector rejected the request (operation={operation}, status={status}, reason={reason})"
            ),
            code: if status == 409 {
                "REAUTHORIZATION_REQUIRED".to_string()
            } else {
                "CONNECTOR_REQUEST_FAILED".to_string()
            },
            status: Some(status),
        });
    }
    serde_json::from_slice(&raw).map_err(|_| BrokerError {
        message: "Paperclip Cloud connector returned an invalid response".to_string(),
        code: "CONNECTOR_BAD_RESPONSE".to_string(),
        status: Some(status),
    })
}

fn base_claims(
    config: &BrokerConfig,
    endpoint_path: &str,
    subject: &str,
    company_id: &str,
    op: &str,
) -> Value {
    let now = now_unix();
    json!({
        "iss": config.instance_id,
        "aud": format!("{}{endpoint_path}", config.base_url.trim_end_matches('/')),
        "sub": subject,
        "cid": company_id,
        "env": config.environment,
        "op": op,
        "iat": now,
        "exp": now + 60,
        "jti": Uuid::now_v7().to_string(),
    })
}

/// Confirmed instance status (TS getConfirmedInstanceStatus): Ok keeps
/// last-known in-process standing on transient errors; 401 ⇒ removed
/// unconfirmed.
async fn confirmed_instance_status(
    state: &AppState,
    config: &BrokerConfig,
) -> Result<(String, bool), BrokerError> {
    let claims = base_claims(
        config,
        "/v1/connector/instance-status",
        "instance-status",
        "instance-status",
        "status",
    );
    match broker_post(state, config, "/v1/connector/instance-status", claims, None).await {
        Ok(resp) => {
            let status = resp
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let active = resp.get("active").and_then(Value::as_bool).unwrap_or(false);
            if status == "active" && active {
                Ok(("active".to_string(), true))
            } else if status == "suspended" && !active {
                Ok(("suspended".to_string(), true))
            } else if status == "removed" && !active {
                Ok(("removed".to_string(), true))
            } else {
                Err(BrokerError {
                    message: "Paperclip Cloud connector returned an invalid instance status"
                        .to_string(),
                    code: "CONNECTOR_BAD_RESPONSE".to_string(),
                    status: None,
                })
            }
        }
        Err(e) if e.status == Some(401) => Ok(("removed".to_string(), false)),
        Err(e) => {
            // Transient (unavailable/5xx/429) keeps last known standing when
            // the local identity says active; approximated from the file.
            let transient = e.code == "CONNECTOR_UNAVAILABLE"
                || matches!(e.status, Some(429) | Some(500..=599));
            if transient
                && let Some(identity) = load_identity(state)
                && identity_matches_target(
                    &identity,
                    &ConnectorTarget {
                        broker_base_url: config.base_url.clone(),
                        environment: config.environment.clone(),
                    },
                )
                && identity.status != "unenrolled"
            {
                return Ok((identity.status.clone(), false));
            }
            Err(e)
        }
    }
}

// ---------------------------------------------------------------------------
// Connector profiles (TS shared profile tables, verbatim scopes)
// ---------------------------------------------------------------------------

pub struct ProfileDef {
    pub provider: &'static str,
    pub scopes: &'static [&'static str],
}

const GOOGLE_AUTH: &str = "https://www.googleapis.com/auth/";

fn google_scopes(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| format!("{GOOGLE_AUTH}{n}")).collect()
}

pub fn profile_definition(profile: &str) -> Option<(String, Vec<String>)> {
    let def = |provider: &str, scopes: Vec<String>| Some((provider.to_string(), scopes));
    match profile {
        "tailscale.tailnet" => def("tailscale", vec!["auth_keys:create:once".to_string()]),
        "slack.manager" => def(
            "slack",
            vec![
                "app_configurations:read".to_string(),
                "app_configurations:write".to_string(),
                "managed_apps:install".to_string(),
            ],
        ),
        "github.bot" | "github.code" => def("github", Vec::new()),
        "linkedin.share" => def(
            "linkedin",
            vec![
                "openid".to_string(),
                "profile".to_string(),
                "email".to_string(),
                "w_member_social".to_string(),
            ],
        ),
        _ if is_asana_profile(profile) => def("asana", vec!["default".to_string()]),
        _ => google_profile(profile).map(|scopes| ("google".to_string(), scopes)),
    }
}

fn is_asana_profile(profile: &str) -> bool {
    // TS isAsanaConnectorProfileId: defined in asana-connectors.ts.
    profile == "asana.mcp"
}

fn google_profile(profile: &str) -> Option<Vec<String>> {
    let scopes: &[&str] = match profile {
        "gmail.read" => &["gmail.readonly"],
        "gmail.draft" => &["gmail.readonly", "gmail.compose"],
        "gmail.archive" => &["gmail.readonly", "gmail.modify"],
        "drive.read" => &["drive.readonly"],
        "drive.write" => &["drive.readonly", "drive.file"],
        "docs.read" => &["documents.readonly"],
        "docs.write" => &["documents"],
        "sheets.read" => &["spreadsheets.readonly"],
        "sheets.write" => &["spreadsheets"],
        "slides.read" => &["presentations.readonly"],
        "slides.write" => &["presentations"],
        "calendar.read" => &[
            "calendar.calendarlist.readonly",
            "calendar.events.freebusy",
            "calendar.events.readonly",
        ],
        "calendar.write" => &["calendar.calendarlist.readonly", "calendar.events"],
        "chat.read" => &["chat.spaces.readonly", "chat.messages.readonly"],
        "chat.write" => &[
            "chat.spaces.readonly",
            "chat.messages.readonly",
            "chat.messages.create",
        ],
        "people.read" => &[
            "directory.readonly",
            "userinfo.profile",
            "contacts.readonly",
        ],
        "workspace-search.read" => &[
            "gmail.readonly",
            "drive.readonly",
            "calendar.readonly",
            "chat.messages.readonly",
        ],
        "workspace.all" => &[
            "gmail.readonly",
            "gmail.compose",
            "drive.readonly",
            "drive.file",
            "documents.readonly",
            "documents",
            "spreadsheets.readonly",
            "spreadsheets",
            "presentations.readonly",
            "presentations",
            "calendar.calendarlist.readonly",
            "calendar.events.readonly",
            "calendar.events.freebusy",
            "calendar.events",
        ],
        _ => return None,
    };
    Some(google_scopes(scopes))
}

pub fn google_submitted_scopes() -> Vec<String> {
    google_profile("workspace.all").unwrap_or_default()
}

pub fn is_google_workspace_scope_grant(scopes: &[String]) -> bool {
    let owned = google_submitted_scopes();
    let submitted: BTreeSet<&str> = owned.iter().map(String::as_str).collect();
    !scopes.is_empty() && scopes.iter().all(|s| submitted.contains(s.as_str()))
}

pub fn google_submitted_scopes_in(scopes: &[String]) -> Vec<String> {
    let owned = google_submitted_scopes();
    let submitted: BTreeSet<&str> = owned.iter().map(String::as_str).collect();
    scopes
        .iter()
        .filter(|s| submitted.contains(s.as_str()))
        .cloned()
        .collect()
}

/// TS googleWorkspaceEffectiveScopes (requested ∩ granted with implies).
pub fn google_effective_scopes(requested: &[String], granted: &[String]) -> Vec<String> {
    let implies: &[(&str, &[&str])] = &[
        ("documents", &["documents.readonly"]),
        ("spreadsheets", &["spreadsheets.readonly"]),
        ("presentations", &["presentations.readonly"]),
        ("calendar.events", &["calendar.events.readonly"]),
        (
            "calendar.readonly",
            &[
                "calendar.calendarlist.readonly",
                "calendar.events.readonly",
                "calendar.events.freebusy",
            ],
        ),
    ];
    fn bare(s: &str) -> &str {
        s.strip_prefix(GOOGLE_AUTH).unwrap_or(s)
    }
    let expand = |scopes: &[String]| -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for s in scopes {
            out.insert(s.clone());
            if let Some((_, implied)) = implies.iter().find(|(k, _)| *k == bare(s)) {
                for i in *implied {
                    out.insert(format!("{GOOGLE_AUTH}{i}"));
                }
            }
        }
        out
    };
    let allowed = expand(requested);
    let effective: Vec<String> = expand(granted)
        .into_iter()
        .filter(|s| allowed.contains(s))
        .collect();
    let mut result: Vec<String> = effective
        .iter()
        .filter(|scope| {
            !effective.iter().any(|broader| {
                broader != *scope
                    && implies
                        .iter()
                        .find(|(k, _)| k == &bare(broader))
                        .map(|(_, implied)| implied.iter().any(|i| bare(scope) == *i))
                        .unwrap_or(false)
            })
        })
        .cloned()
        .collect();
    result.sort();
    result
}

fn same_string_set(actual: &[String], expected: &[String]) -> bool {
    let a: BTreeSet<&str> = actual.iter().map(String::as_str).collect();
    let e: BTreeSet<&str> = expected.iter().map(String::as_str).collect();
    a.len() == actual.len() && a == e
}

// ---------------------------------------------------------------------------
// Guards (house bundles; OD-4/OD-5 recorded)
// ---------------------------------------------------------------------------

fn require_board(actor: &Actor) -> Result<(), ApiError> {
    actor.require_board()
}

fn is_instance_admin_actor(actor: &Actor) -> bool {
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

fn require_instance_admin(actor: &Actor) -> Result<(), ApiError> {
    actor.require_board()?;
    if is_instance_admin_actor(actor) {
        Ok(())
    } else {
        Err(ApiError::forbidden("Instance admin access required"))
    }
}

fn enrollment_principal(actor: &Actor) -> String {
    match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => format!("user:{user_id}"),
        Actor::Board { source, .. } => format!("source:{}", source_label(*source)),
        Actor::Agent { .. } => "source:agent".to_string(),
        Actor::None => "source:none".to_string(),
    }
}

fn source_label(source: BoardSource) -> &'static str {
    match source {
        BoardSource::LocalImplicit => "local_implicit",
        BoardSource::Session => "session",
        BoardSource::BoardKey => "board_key",
    }
}

fn json_object(text: &str) -> Map<String, Value> {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

async fn log_activity(
    state: &AppState,
    company_id: Uuid,
    user_id: &str,
    action: &str,
    entity_type: &str,
    entity_id: &str,
    details: Value,
) -> Result<(), ApiError> {
    state
        .store
        .log_activity(
            company_id,
            "user",
            user_id,
            action,
            entity_type,
            entity_id,
            None,
            None,
            &details,
        )
        .await
        .map_err(ApiError::from)?;
    Ok(())
}

/// Instance-removed sweep (W3-12 slice scope, D2): delete owned Google
/// refresh-token secrets for cloud-strategy connections. The durable
/// retry queue is W3-12b.
async fn sweep_instance_removed(state: &AppState) -> Result<(), ApiError> {
    let companies = state.store.list_companies().await.map_err(ApiError::from)?;
    for company in companies {
        let connections = state
            .store
            .list_tool_connections(company.id)
            .await
            .map_err(ApiError::from)?;
        for conn in connections {
            let config = json_object(&conn.config);
            let strategy = config
                .get("oauth")
                .and_then(|o| o.get("strategy"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !matches!(
                strategy,
                "paperclip_cloud_connector" | "paperclip_id_connector"
            ) {
                continue;
            }
            let refs: Vec<Value> = serde_json::from_str::<Value>(&conn.credential_secret_refs)
                .ok()
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            for r in &refs {
                if r.get("configPath").and_then(Value::as_str) == Some("oauth.refresh_token")
                    && let Some(sid) = r
                        .get("secretId")
                        .and_then(Value::as_str)
                        .and_then(|s| Uuid::parse_str(s).ok())
                {
                    let _ = state.store.delete_secret(sid).await;
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Enrollment routes
// ---------------------------------------------------------------------------

async fn enrollment_status_route(
    State(state): State<AppState>,
    actor: Actor,
) -> Result<Response, ApiError> {
    require_board(&actor)?;
    let can_end = is_instance_admin_actor(&actor);
    let mut local = local_status(&state)?;
    if local.get("configured").and_then(Value::as_bool) != Some(true)
        && local.get("status").and_then(Value::as_str) != Some("pending")
        && local.get("status").and_then(Value::as_str) != Some("unenrolled")
    {
        return Ok(Json(local).into_response());
    }
    let identity = load_identity(&state);
    let Some(identity) = identity else {
        return Ok(Json(local).into_response());
    };
    if identity.status == "unenrolled" {
        return Ok(Json(local).into_response());
    }
    let config = match broker_config(&state) {
        Ok(c) => c,
        Err(_) => return Ok(Json(local).into_response()),
    };
    match confirmed_instance_status(&state, &config).await {
        Ok((status, confirmed)) => {
            if confirmed && status == "removed" {
                if can_end {
                    let _ = sweep_instance_removed(&state).await;
                }
                local["configured"] = json!(false);
                local["status"] = json!("not_configured");
            } else if status == "active" {
                local["configured"] = json!(true);
                local["status"] = json!("active");
            } else if status == "suspended" {
                local["configured"] = json!(false);
                local["status"] = json!("suspended");
            } else {
                local["configured"] = json!(false);
                local["status"] = json!("not_configured");
            }
            Ok(Json(local).into_response())
        }
        Err(e) => {
            let transient = e.code == "CONNECTOR_UNAVAILABLE"
                || matches!(e.status, Some(429) | Some(500..=599));
            if transient {
                local["status"] = json!("unreachable");
            } else {
                local["status"] = json!("unverified");
            }
            local["configured"] = json!(false);
            Ok(Json(local).into_response())
        }
    }
}

fn normalize_instance_origin(raw: &str) -> Result<String, ApiError> {
    // TS feeds an already-origin value; the house callback URL carries a
    // path, so reduce to its origin and apply scheme/host rules here.
    let url = reqwest::Url::parse(raw.trim()).map_err(|_| {
        ApiError::validation("Paperclip Cloud enrollment requires HTTPS except on loopback")
    })?;
    let host = url.host_str().unwrap_or_default();
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback_host(host)) {
        return Err(ApiError::validation(
            "Paperclip Cloud enrollment requires HTTPS except on loopback",
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ApiError::validation(
            "Paperclip Cloud enrollment requires an exact origin",
        ));
    }
    Ok(url.origin().ascii_serialization())
}

fn normalize_return_to(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    if raw.is_empty() || raw.len() > 2048 {
        return None;
    }
    // TS normalizes against the synthetic http://paperclip.local origin.
    let candidate = if raw.starts_with('/') {
        format!("http://paperclip.local{raw}")
    } else {
        raw.to_string()
    };
    let url = reqwest::Url::parse(&candidate).ok()?;
    if url.origin().ascii_serialization() != "http://paperclip.local" {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if !matches!(
        url.path(),
        "/apps/connect" | "/apps/chat/connect" | "/apps/tailscale"
    ) {
        return None;
    }
    let mut out = url.path().to_string();
    if let Some(q) = url.query() {
        out.push('?');
        out.push_str(q);
    }
    Some(out)
}

#[derive(Deserialize)]
struct EnrollmentStartBody {
    #[serde(rename = "companyId")]
    company_id: Option<String>,
    #[serde(rename = "returnTo")]
    return_to: Option<String>,
    label: Option<String>,
}

fn parse_rfc3339_to_unix(text: &str) -> Option<i64> {
    // Minimal ISO8601 parser for the expiresAt comparisons we need.
    let bytes = text.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let num =
        |start: usize, len: usize| -> Option<i64> { text.get(start..start + len)?.parse().ok() };
    let year = num(0, 4)?;
    let month = num(5, 2)?;
    let day = num(8, 2)?;
    let hour = num(11, 2)?;
    let min = num(14, 2)?;
    let sec = num(17, 2)?;
    let days = days_from_civil(year, month as u32, day as u32);
    Some(days * 86400 + hour * 3600 + min * 60 + sec)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

async fn enrollment_start_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    actor: Actor,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    require_instance_admin(&actor)?;
    let parsed: EnrollmentStartBody = serde_json::from_value(body).unwrap_or(EnrollmentStartBody {
        company_id: None,
        return_to: None,
        label: None,
    });
    let company_raw = parsed.company_id.clone().unwrap_or_default();
    if company_raw.is_empty() {
        return Err(ApiError::bad_request(
            "Paperclip Cloud enrollment requires a company",
        ));
    }
    let company_id = parse_company(&company_raw)?;
    let membership = board_membership(&state, &actor, company_id).await?;
    let origin_raw = oauth_callback_url(&headers).ok_or_else(|| {
        ApiError::validation("Paperclip Cloud enrollment requires a public origin")
    })?;
    let origin = normalize_instance_origin(&origin_raw)?;
    let return_to = normalize_return_to(parsed.return_to.as_deref());
    let initiated_by = enrollment_principal(&actor);
    let label = parsed
        .label
        .clone()
        .filter(|l| !l.trim().is_empty())
        .or_else(|| env_get("PAPERCLIP_INSTANCE_ID"))
        .unwrap_or_else(|| "Self-hosted Paperclip".to_string());

    let _guard = enrollment_mutation_lock().lock().await;
    let start = async {
        if has_managed_override() {
            return Err(ApiError::internal(
                "Paperclip Cloud self-host enrollment is unavailable with managed identity configuration",
            ));
        }
        let target = connector_target(load_identity(&state).as_ref())?;
        let mut identity = match load_identity(&state) {
            None => create_identity(&state)?,
            Some(existing) => {
                if !identity_matches_target(&existing, &target) {
                    if existing.status == "active" {
                        return Err(ApiError::internal(
                            "Paperclip Cloud connector is enrolled with another target",
                        ));
                    }
                    create_identity(&state)?
                } else {
                    existing
                }
            }
        };
        if identity.status == "pending"
            && let Some(p) = &identity.pending
            && parse_rfc3339_to_unix(&p.expires_at).map(|t| t > now_unix()).unwrap_or(false)
        {
            if p.origin != origin {
                return Err(ApiError::internal(
                    "Paperclip Cloud enrollment is already pending for another origin",
                ));
            }
            if p.company_id.as_deref() != parsed.company_id.as_deref() {
                return Err(ApiError::internal(
                    "Paperclip Cloud enrollment is already pending for another company",
                ));
            }
            if let Some(have) = &p.initiated_by
                && initiated_by != *have
            {
                return Err(ApiError::internal(
                    "Paperclip Cloud enrollment is already pending for another administrator",
                ));
            }
            return local_status(&state);
        }
        let return_state = b64url_encode(&urandom_bytes(32)?);
        let req_body = json!({
            "instanceId": identity.instance_id,
            "environment": identity.environment,
            "origin": origin,
            "returnUri": format!("{origin}/api/tools/oauth/cloud-connector/enrollment-callback"),
            "returnState": return_state,
            "label": label,
            "signPublicKey": identity.sign_public_key,
            "sealPublicKey": identity.seal_public_key,
        });
        let endpoint = format!("{}/v1/connector/enrollments", identity.broker_base_url.trim_end_matches('/'));
        let allow_private = ssrf::allow_private_for(&state.config);
        let guarded = ssrf::guard_remote_endpoint(&endpoint, allow_private).await?;
        let client = ssrf::pinned_client(&guarded)?;
        let url = guarded.url.clone();
        let (status, _, raw) = ssrf::guarded_request(
            &client,
            reqwest::Method::POST,
            &url,
            &[
                (
                    reqwest::header::HeaderName::from_static("content-type"),
                    reqwest::header::HeaderValue::from_static("application/json"),
                ),
                (
                    reqwest::header::HeaderName::from_static("accept"),
                    reqwest::header::HeaderValue::from_static("application/json"),
                ),
            ],
            Some(req_body.to_string()),
            256 * 1024,
        )
        .await?;
        if !(200..300).contains(&status) {
            return Err(ApiError::internal("Paperclip Cloud enrollment is unavailable"));
        }
        let resp: Value = serde_json::from_slice(&raw)
            .map_err(|_| ApiError::internal("Paperclip Cloud returned an invalid enrollment response"))?;
        let enrollment_id = resp
            .get("enrollmentId")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::internal("Paperclip Cloud returned an invalid enrollment response"))?
            .to_string();
        let verification_url = resp
            .get("verificationUrl")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::internal("Paperclip Cloud returned an invalid enrollment response"))?
            .to_string();
        let expires_at = resp
            .get("expiresAt")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::internal("Paperclip Cloud returned an invalid enrollment response"))?
            .to_string();
        let vurl = reqwest::Url::parse(&verification_url)
            .map_err(|_| ApiError::internal("Paperclip Cloud returned an invalid enrollment destination"))?;
        let id_params: Vec<_> = vurl.query_pairs().filter(|(k, _)| k == "id").collect();
        if vurl.origin().ascii_serialization() != identity.broker_base_url
            || !vurl.username().is_empty()
            || vurl.password().is_some()
            || vurl.fragment().is_some()
            || vurl.path() != "/connections/enroll"
            || id_params.len() != 1
            || id_params[0].1 != enrollment_id
        {
            return Err(ApiError::internal(
                "Paperclip Cloud returned an invalid enrollment destination",
            ));
        }
        identity.status = "pending".to_string();
        identity.pending = Some(PendingEnrollment {
            enrollment_id: enrollment_id.clone(),
            return_state,
            origin: origin.clone(),
            expires_at: expires_at.clone(),
            company_id: parsed.company_id.clone(),
            initiated_by: Some(initiated_by.clone()),
            return_to: return_to.clone(),
        });
        save_identity(&state, &identity)?;
        let mut status_json = local_status(&state)?;
        status_json["verificationUrl"] = json!(verification_url);
        status_json["expiresAt"] = json!(expires_at);
        Ok(status_json)
    }
    .await;
    match start {
        Ok(status_json) => {
            let instance_id = status_json
                .get("instanceId")
                .and_then(Value::as_str)
                .unwrap_or("pending")
                .to_string();
            let _ = log_activity(
                &state,
                company_id,
                &membership.user_id,
                "paperclip_cloud_connector.enrollment_started",
                "connector_instance",
                &instance_id,
                json!({
                    "environment": status_json.get("environment"),
                    "status": status_json.get("status"),
                }),
            )
            .await;
            Ok((StatusCode::CREATED, Json(status_json)).into_response())
        }
        Err(_) => Err(ApiError::validation(
            "Paperclip Cloud enrollment could not be started",
        )),
    }
}

#[derive(Deserialize)]
struct EnrollmentCallbackQuery {
    enrollment_id: Option<String>,
    approval_code: Option<String>,
    state: Option<String>,
}

fn enrollment_return_path(issue_prefix: &str, return_to: Option<&str>) -> String {
    match return_to.and_then(|r| normalize_return_to(Some(r))) {
        Some(path) => {
            let sep = if path.contains('?') { '&' } else { '?' };
            format!("/{issue_prefix}{path}{sep}cloud_connector=enrolled")
        }
        None => format!("/{issue_prefix}/apps/connections?cloud_connector=enrolled"),
    }
}

async fn enrollment_callback_route(
    State(state): State<AppState>,
    Query(query): Query<EnrollmentCallbackQuery>,
    actor: Actor,
) -> Result<Response, ApiError> {
    require_instance_admin(&actor)?;
    let enrollment_id = query.enrollment_id.clone().unwrap_or_default();
    let approval_code = query.approval_code.clone().unwrap_or_default();
    let state_raw = query.state.clone().unwrap_or_default();
    if enrollment_id.is_empty() || approval_code.is_empty() || state_raw.is_empty() {
        return Err(ApiError::bad_request(
            "Invalid Paperclip Cloud enrollment callback",
        ));
    }
    let identity = load_identity(&state);
    let pending = identity.as_ref().and_then(|i| i.pending.clone());
    let principal = enrollment_principal(&actor);
    if let Some(p) = &pending {
        if let Some(company_raw) = &p.company_id {
            let cid = Uuid::parse_str(company_raw).ok();
            let allowed = match cid {
                Some(cid) => board_membership(&state, &actor, cid).await.is_ok(),
                None => false,
            };
            if !allowed {
                return Err(ApiError::not_found("Paperclip Cloud enrollment not found"));
            }
        }
        if let Some(want) = &p.initiated_by
            && want != &principal
        {
            return Err(ApiError::not_found("Paperclip Cloud enrollment not found"));
        }
    }
    let company = match pending.as_ref().and_then(|p| p.company_id.clone()) {
        Some(cid_raw) => {
            let cid = Uuid::parse_str(&cid_raw)
                .map_err(|_| ApiError::not_found("Paperclip Cloud enrollment not found"))?;
            state
                .store
                .get_company(cid)
                .await
                .map_err(|_| ApiError::not_found("Paperclip Cloud enrollment not found"))?
        }
        None => return Err(ApiError::not_found("Paperclip Cloud enrollment not found")),
    };
    let _guard = enrollment_mutation_lock().lock().await;
    let complete = async {
        let identity = load_identity(&state).ok_or_else(|| ApiError::internal("bad state"))?;
        let pending = identity.pending.clone().ok_or_else(|| ApiError::internal("bad state"))?;
        let target = connector_target(Some(&identity))?;
        if has_managed_override()
            || identity.status != "pending"
            || pending.enrollment_id != enrollment_id
            || pending.return_state != state_raw
            || !parse_rfc3339_to_unix(&pending.expires_at).map(|t| t > now_unix()).unwrap_or(false)
            || !identity_matches_target(&identity, &target)
        {
            return Err(ApiError::internal("Invalid or expired Paperclip Cloud enrollment state"));
        }
        let config = BrokerConfig {
            base_url: identity.broker_base_url.clone(),
            instance_id: identity.instance_id.clone(),
            environment: identity.environment.clone(),
            sign_seed: seed32(&identity.sign_private_key)?,
            seal_seed: seed32(&identity.seal_private_key)?,
        };
        let audience = format!("{}/v1/connector/enrollment-claims", config.base_url.trim_end_matches('/'));
        let now = now_unix();
        let ah = b64url_encode(&Sha256::digest(approval_code.as_bytes()));
        let claims = json!({
            "iss": config.instance_id,
            "aud": audience,
            "sub": "self-hosted-admin",
            "cid": "self-hosted",
            "env": config.environment,
            "op": "enroll",
            "iat": now,
            "exp": now + 60,
            "jti": Uuid::now_v7().to_string(),
            "ah": ah,
        });
        let request = sign_jws(&claims, &config.sign_seed)?;
        let body = json!({"request": request, "enrollmentId": enrollment_id, "approvalCode": approval_code});
        let allow_private = ssrf::allow_private_for(&state.config);
        let guarded = ssrf::guard_remote_endpoint(&audience, allow_private).await?;
        let client = ssrf::pinned_client(&guarded)?;
        let url = guarded.url.clone();
        let (status, _, raw) = ssrf::guarded_request(
            &client,
            reqwest::Method::POST,
            &url,
            &[
                (
                    reqwest::header::HeaderName::from_static("content-type"),
                    reqwest::header::HeaderValue::from_static("application/json"),
                ),
                (
                    reqwest::header::HeaderName::from_static("accept"),
                    reqwest::header::HeaderValue::from_static("application/json"),
                ),
            ],
            Some(body.to_string()),
            256 * 1024,
        )
        .await?;
        if !(200..300).contains(&status) {
            return Err(ApiError::internal("Paperclip Cloud enrollment could not be completed"));
        }
        let resp: Value =
            serde_json::from_slice(&raw).map_err(|_| ApiError::internal("bad binding"))?;
        let origins: Vec<String> = resp
            .get("origins")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default();
        if resp.get("id").and_then(Value::as_str) != Some(identity.instance_id.as_str())
            || resp.get("environment").and_then(Value::as_str) != Some(identity.environment.as_str())
            || !origins.iter().any(|o| o == &pending.origin)
        {
            return Err(ApiError::internal(
                "Paperclip Cloud returned an invalid enrollment binding",
            ));
        }
        let mut updated = identity.clone();
        updated.status = "active".to_string();
        updated.origins = origins;
        updated.pending = None;
        updated.enrolled_at = Some(rfc3339_now());
        save_identity(&state, &updated)?;
        local_status(&state)
    }
    .await;
    let status_json = match complete {
        Ok(s) => s,
        Err(_) => {
            return Err(ApiError::bad_request(
                "Invalid or expired Paperclip Cloud enrollment callback",
            ));
        }
    };
    let _ = log_activity(
        &state,
        company.id,
        &enrollment_principal(&actor),
        "paperclip_cloud_connector.enrollment_completed",
        "connector_instance",
        status_json
            .get("instanceId")
            .and_then(Value::as_str)
            .unwrap_or(&enrollment_id),
        json!({
            "environment": status_json.get("environment"),
            "status": status_json.get("status"),
        }),
    )
    .await;
    let return_to = pending.as_ref().and_then(|p| p.return_to.clone());
    if let Some(rt) = &return_to
        && rt.contains("enrollment_host=dialog")
    {
        let html = "<!doctype html><html><head><title>Paperclip connected</title></head><body>\
             <p>Paperclip connected.</p><script>window.close();</script></body></html>";
        return Ok((
            StatusCode::OK,
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
            html,
        )
            .into_response());
    }
    let location = enrollment_return_path(&company.issue_prefix, return_to.as_deref());
    Ok((
        StatusCode::SEE_OTHER,
        [(axum::http::header::LOCATION, location)],
    )
        .into_response())
}

// ---------------------------------------------------------------------------
// OAuth state validation (house substrate; OD-4)
// ---------------------------------------------------------------------------

fn actor_user(actor: &Actor) -> Option<String> {
    match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => Some(user_id.to_string()),
        Actor::Board { .. } => Some("local-board".to_string()),
        Actor::Agent {
            responsible_user_id,
            ..
        } => Some(responsible_user_id.clone()),
        Actor::None => None,
    }
}

async fn peek_state(
    state: &AppState,
    state_raw: &str,
) -> Result<Option<paperclip_db::ToolOauthStateRow>, ApiError> {
    state
        .store
        .get_tool_oauth_state(&sha256_hex(state_raw))
        .await
        .map_err(ApiError::from)
}

fn state_expired(row: &paperclip_db::ToolOauthStateRow) -> bool {
    parse_rfc3339_to_unix(&row.expires_at)
        .map(|t| t <= now_unix())
        .unwrap_or(true)
}

/// TS validateOAuthState messages (codes dropped per house envelope).
fn validate_state(row: &paperclip_db::ToolOauthStateRow, actor: &Actor) -> Result<(), ApiError> {
    if state_expired(row) {
        return Err(ApiError::bad_request("OAuth state has expired"));
    }
    let user = actor_user(actor).unwrap_or_default();
    if let Some(subject) = &row.subject_user_id
        && subject != &user
    {
        return Err(ApiError::forbidden(
            "OAuth callback user does not match the requested subject",
        ));
    }
    Ok(())
}

async fn consume_state_now(
    state: &AppState,
    state_raw: &str,
    row: &paperclip_db::ToolOauthStateRow,
) -> Result<(), ApiError> {
    let _ = row;
    state
        .store
        .consume_tool_oauth_state(&sha256_hex(state_raw))
        .await
        .map_err(ApiError::from)?;
    Ok(())
}

fn connection_intent_html(outcome: &str, code: Option<&str>) -> String {
    let code_part = match (outcome, code) {
        ("failed", Some(c)) => format!(",\"code\":\"{c}\""),
        _ => String::new(),
    };
    format!(
        "<!doctype html><html><head><title>Paperclip</title></head><body>\
         <script>window.opener&&window.opener.postMessage({{type:\"paperclip.connection-intent.oauth\",outcome:\"{outcome}\"{code_part}}},\"*\");\
         window.close();</script></body></html>"
    )
}

fn accepts_html(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains("text/html"))
        .unwrap_or(false)
}

fn permissions_path(company_prefix: &str, connection_id: Uuid) -> String {
    format!("/{company_prefix}/apps/{connection_id}/permissions")
}

fn oauth_recovery_path(
    row: &paperclip_db::ToolConnectionRow,
    company_prefix: &str,
    outcome: &str,
    code: &str,
) -> String {
    let config = json_object(&row.config);
    let source_template = config
        .get("sourceTemplateKey")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if row.status == "draft" && !source_template.is_empty() {
        let base = if row.credential_source == "vercel_connect" {
            format!("/{company_prefix}/apps/vercel-connect")
        } else {
            format!("/{company_prefix}/apps/connect")
        };
        return format!(
            "{base}?source={source_template}&resume={}&oauth={outcome}&code={code}",
            row.id
        );
    }
    format!(
        "{}?oauth={outcome}&code={code}",
        permissions_path(company_prefix, row.id)
    )
}

async fn assert_access_branch(
    state: &AppState,
    actor: &Actor,
    membership: &Membership,
    row: &paperclip_db::ToolConnectionRow,
    subject_user_id: &Option<String>,
) -> Result<(), ApiError> {
    let user = actor_user(actor).unwrap_or_default();
    if subject_user_id.as_deref() == Some(user.as_str()) {
        // TS assertToolConnectionAccess (subject path): active membership
        // already fenced by board_membership above.
        return Ok(());
    }
    crate::routes_tool_machine_signin::assert_configure_access(state, actor, membership, row).await
}

// ---------------------------------------------------------------------------
// Cloud / paperclip-id callback (SAME handler both paths)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct CloudCallbackQuery {
    state: Option<String>,
    claim_id: Option<String>,
    error: Option<String>,
}

fn profile_from_connection(
    row: &paperclip_db::ToolConnectionRow,
) -> Option<(String, String, String)> {
    // (oauthStrategy, connectorProfile, provider) via gallery method def.
    let config = json_object(&row.config);
    let source_template = config.get("sourceTemplateKey").and_then(Value::as_str)?;
    let app = crate::routes_tool_gallery::find_gallery_app(source_template)?;
    let method_key = config.get("connectionMethodKey").and_then(Value::as_str);
    let method = crate::routes_tool_gallery::resolve_method(&app, method_key)?;
    let strategy = method
        .get("oauthStrategy")
        .and_then(Value::as_str)?
        .to_string();
    let profile = method
        .get("connectorProfile")
        .and_then(Value::as_str)?
        .to_string();
    let (provider, _) = profile_definition(&profile).unwrap_or_default();
    Some((strategy, profile, provider))
}

async fn cloud_callback_inner(
    state: &AppState,
    headers: &HeaderMap,
    query: &CloudCallbackQuery,
    actor: &Actor,
) -> Result<Response, ApiError> {
    require_board(actor)?;
    let state_raw = query.state.clone().unwrap_or_default();
    let html = accepts_html(headers);
    let peeked = if state_raw.is_empty() {
        None
    } else {
        peek_state(state, &state_raw).await?
    };
    if peeked.is_none() && html {
        return Ok((
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
            connection_intent_html("failed", Some("oauth_state_missing")),
        )
            .into_response());
    }
    let Some(state_row) = peeked else {
        return Err(ApiError::bad_request("Invalid or expired OAuth state"));
    };
    // Company access fence (house board_membership 404s cross-company).
    let membership = board_membership(state, actor, state_row.company_id).await?;
    let row = state
        .store
        .get_tool_connection_in_company(state_row.company_id, state_row.connection_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("Tool connection not found"))?;
    assert_access_branch(state, actor, &membership, &row, &state_row.subject_user_id).await?;
    let is_intent = state_row.interaction_id.is_some();
    let prefix = state
        .store
        .get_company(state_row.company_id)
        .await
        .map(|c| c.issue_prefix)
        .unwrap_or_default();

    match complete_cloud_callback(state, actor, &state_row, &row, query).await {
        Ok(result) => {
            let details = json!({
                "applicationId": row.application_id.to_string(),
                "catalogEntryCount": result.get("catalog").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
                "provider": result.get("_provider").cloned().unwrap_or(json!("managed")),
            });
            let _ = log_activity(
                state,
                row.company_id,
                &membership.user_id,
                "tool_app.oauth_connected",
                "tool_connection",
                &row.id.to_string(),
                details,
            )
            .await;
            let mut result = result;
            result.as_object_mut().map(|o| o.remove("_provider"));
            if html && is_intent {
                return Ok((
                    StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    connection_intent_html("connected", None),
                )
                    .into_response());
            }
            if html {
                let location = format!("{}?success=1", permissions_path(&prefix, row.id));
                return Ok((
                    StatusCode::SEE_OTHER,
                    [(axum::http::header::LOCATION, location)],
                )
                    .into_response());
            }
            Ok(Json(result).into_response())
        }
        Err(err) => {
            if !html {
                return Err(err);
            }
            let message = err.to_string();
            let denied = message.contains("authorization did not complete")
                && query.error.as_deref() == Some("access_denied");
            let code = if denied {
                "oauth_authorization_denied"
            } else {
                "oauth_callback_failed"
            };
            let _ = log_activity(
                state,
                row.company_id,
                &membership.user_id,
                "tool_app.oauth_failed",
                "tool_connection",
                &row.id.to_string(),
                json!({"code": code, "status": 400, "message": message}),
            )
            .await;
            if is_intent {
                let outcome = if denied { "declined" } else { "failed" };
                return Ok((
                    StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    connection_intent_html(outcome, Some(code)),
                )
                    .into_response());
            }
            let outcome = if denied { "denied" } else { "failed" };
            let location = oauth_recovery_path(&row, &prefix, outcome, code);
            Ok((
                StatusCode::SEE_OTHER,
                [(axum::http::header::LOCATION, location)],
            )
                .into_response())
        }
    }
}

async fn complete_cloud_callback(
    state: &AppState,
    actor: &Actor,
    state_row: &paperclip_db::ToolOauthStateRow,
    row: &paperclip_db::ToolConnectionRow,
    query: &CloudCallbackQuery,
) -> Result<Value, ApiError> {
    validate_state(state_row, actor)?;
    let config = json_object(&row.config);
    let provider_name = crate::routes_tool_gallery::find_gallery_app(
        config
            .get("sourceTemplateKey")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    )
    .and_then(|a| a.get("name").and_then(Value::as_str).map(str::to_owned))
    .unwrap_or_else(|| "Google Workspace".to_string());
    let state_raw = query.state.clone().unwrap_or_default();
    if query.error.is_some() {
        consume_state_now(state, &state_raw, state_row).await?;
        return Err(ApiError::bad_request(format!(
            "{provider_name} authorization did not complete. Start a new {provider_name} connection to try again."
        )));
    }
    let claim_id = query.claim_id.clone().unwrap_or_default();
    if claim_id.is_empty() {
        return Err(ApiError::bad_request(format!(
            "{provider_name} callback is missing a claim identifier"
        )));
    }
    // Strategy/profile gates (before claim, per TS ordering).
    let (strategy, profile_id, provider) = profile_from_connection(row).ok_or_else(|| {
        ApiError::bad_request("OAuth state does not belong to a managed connector flow")
    })?;
    if !matches!(
        strategy.as_str(),
        "paperclip_cloud_connector" | "paperclip_id_connector"
    ) || (state_row.subject_user_id.is_none() && state_row.subject_agent_id.is_none())
    {
        return Err(ApiError::bad_request(
            "OAuth state does not belong to a managed connector flow",
        ));
    }
    let (defined_provider, definition_scopes) = profile_definition(&profile_id)
        .ok_or_else(|| ApiError::bad_request("Managed connector profile is invalid"))?;
    let _ = defined_provider;
    // What somebody signs in with is sent to the server right away.
    let account = r#"{"externalId":"new"}"#;
    let person = state_row.subject_user_id.as_deref();
    crate::services::tool_servers::check_way(state, row, account, person)
        .await
        .map_err(ApiError::from)?;
    let config_broker = broker_config(state).map_err(|_| {
        ApiError::validation(format!(
            "{provider_name} connections through Paperclip are not available on this instance yet"
        ))
    })?;
    let connector_subject = match (&state_row.subject_agent_id, &state_row.subject_user_id) {
        (Some(agent), _) => format!("agent:{agent}"),
        (_, Some(user)) => user.clone(),
        _ => unreachable!(),
    };
    let requested_scopes: Vec<String> = state_row
        .requested_scopes
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.as_array().cloned())
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let submitted_scopes: Vec<String> =
        if profile_id == "workspace.all" && !requested_scopes.is_empty() {
            requested_scopes.clone()
        } else {
            definition_scopes.clone()
        };
    // Claim FIRST (critic-corrected ordering), sealed response opened
    // with binding params (submitted scopes for AAD unless workspace.all).
    let aad_scopes = submitted_scopes.clone();
    let credentials = {
        let endpoint = "/v1/connector/claims";
        let mut claims = base_claims(
            &config_broker,
            endpoint,
            &connector_subject,
            &state_row.company_id.to_string(),
            "claim",
        );
        claims["cl"] = json!(claim_id);
        claims["rid"] = json!(state_raw);
        claims["prv"] = json!(provider);
        claims["prf"] = json!(profile_id);
        claims["scp"] = json!(submitted_scopes);
        let resp = broker_post(state, &config_broker, endpoint, claims, None)
            .await
            .map_err(|e| e.as_validation())?;
        let sealed = resp.get("sealed").cloned().ok_or_else(|| {
            ApiError::validation("Paperclip Cloud connector returned an invalid sealed credential")
        })?;
        crate::cloud_crypto::open_envelope(
            &sealed,
            &config_broker.seal_seed,
            &config_broker.instance_id,
            &config_broker.environment,
            &provider,
            &profile_id,
            &aad_scopes,
        )?
    };
    // Binding checks (TS openCredentials).
    if credentials.get("instanceId").and_then(Value::as_str)
        != Some(config_broker.instance_id.as_str())
        || credentials.get("environment").and_then(Value::as_str)
            != Some(config_broker.environment.as_str())
        || credentials.get("subject").and_then(Value::as_str) != Some(connector_subject.as_str())
        || credentials.get("companyId").and_then(Value::as_str)
            != Some(state_row.company_id.to_string().as_str())
        || credentials.get("provider").and_then(Value::as_str) != Some(provider.as_str())
    {
        return Err(ApiError::validation(
            "Paperclip Cloud credential binding did not match",
        ));
    }
    if credentials.get("profile").and_then(Value::as_str) != Some(profile_id.as_str()) {
        return Err(ApiError::validation(
            "Paperclip Cloud connector profile binding did not match",
        ));
    }
    let mut granted_scopes: Vec<String> = credentials
        .get("scopes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if profile_id == "workspace.all" {
        let requested = google_submitted_scopes_in(&requested_scopes);
        granted_scopes =
            google_effective_scopes(&requested, &google_submitted_scopes_in(&granted_scopes));
        if !is_google_workspace_scope_grant(&granted_scopes) {
            return Err(ApiError::validation(
                "Google did not grant any selected service permissions",
            ));
        }
    } else if !same_string_set(&granted_scopes, &definition_scopes) {
        return Err(ApiError::validation(
            "Paperclip Cloud scope grant did not match",
        ));
    }
    let access_token = credentials
        .get("accessToken")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let refresh_token = credentials
        .get("refreshToken")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if (provider == "google" || provider == "asana") && refresh_token.is_none() {
        return Err(ApiError::validation(format!(
            "{provider_name} did not return offline access. Reconnect and grant the requested permissions."
        )));
    }
    let authorizing_user_id = state_row
        .subject_user_id
        .clone()
        .or_else(|| Some(state_row.created_by_user_id.clone()));
    let Some(authorizing_user_id) = authorizing_user_id.filter(|s| !s.is_empty()) else {
        return Err(ApiError::forbidden(format!(
            "A signed-in connection manager must authorize {provider_name}"
        )));
    };
    // Membership recheck (active non-viewer) via direct row read.
    let authorizer_value = state
        .store
        .find_membership(state_row.company_id, "user", &authorizing_user_id)
        .await
        .map_err(ApiError::from)?;
    let (auth_status, auth_role) = match &authorizer_value {
        Some(v) => (
            v.get("status")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            v.get("membershipRole")
                .and_then(Value::as_str)
                .map(str::to_string),
        ),
        None => (String::new(), None),
    };
    if auth_status != "active" || auth_role.as_deref() == Some("viewer") {
        return Err(ApiError::forbidden(format!(
            "Your company membership no longer permits connection changes. Restore non-viewer access before you connect {provider_name} again."
        )));
    }
    if state_row.subject_agent_id.is_some() {
        let manager_membership = Membership {
            status: auth_status.clone(),
            role: auth_role.clone(),
            user_id: authorizing_user_id.clone(),
        };
        let manager_quiet =
            is_manager_quiet(state, actor, state_row.company_id, &manager_membership)
                .await
                .unwrap_or(false);
        let can_manage =
            matches!(auth_role.as_deref(), Some("owner") | Some("admin")) || manager_quiet;
        if !can_manage {
            return Err(ApiError::forbidden(
                "Only a connection manager can authorize a dedicated agent identity.",
            ));
        }
    }
    // Conditional state delete inside the persistence step (expiry-gated).
    if state_expired(state_row) {
        return Err(ApiError::bad_request(
            "OAuth state was not found, expired, or has already been used",
        ));
    }
    // Vault writes.
    let personal = row.credential_policy == "per_user";
    let agent_policy = row.credential_policy == "per_agent";
    let grant_kind = if agent_policy {
        "agent"
    } else if personal {
        "user"
    } else {
        "organization"
    };
    let _ = (personal, agent_policy);
    let access_sid = crate::routes_tool_machine_signin::vault_write(
        state,
        row.company_id,
        row.id,
        "oauth.access_token",
        &access_token,
        &authorizing_user_id,
    )
    .await?;
    let refresh_sid = match &refresh_token {
        Some(rt) => Some(
            crate::routes_tool_machine_signin::vault_write(
                state,
                row.company_id,
                row.id,
                "oauth.refresh_token",
                rt,
                &authorizing_user_id,
            )
            .await?,
        ),
        None => None,
    };
    // Existing grant match + refs merge.
    let grants = state
        .store
        .list_tool_connection_grants(row.company_id, row.id)
        .await
        .map_err(ApiError::from)?;
    let existing_grant = grants.iter().find(|g| {
        g.kind == grant_kind
            && match grant_kind {
                "agent" => g.subject_agent_id == state_row.subject_agent_id,
                "user" => g.subject_user_id == state_row.subject_user_id,
                _ => g.is_default,
            }
    });
    let mut refs: Vec<Value> = match existing_grant {
        Some(g) => serde_json::from_str::<Value>(&g.credential_secret_refs)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default(),
        None => {
            if personal || agent_policy {
                Vec::new()
            } else {
                serde_json::from_str::<Value>(&row.credential_secret_refs)
                    .ok()
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default()
            }
        }
    };
    refs.retain(|r| {
        !matches!(
            r.get("configPath").and_then(Value::as_str),
            Some("oauth.access_token") | Some("oauth.refresh_token")
        )
    });
    refs.push(crate::routes_tool_machine_signin::make_ref(
        access_sid,
        "oauth.access_token",
        true,
        Some(&format!("{provider_name} access token")),
    ));
    if let Some(sid) = refresh_sid {
        refs.push(crate::routes_tool_machine_signin::make_ref(
            sid,
            "oauth.refresh_token",
            false,
            Some(&format!("{provider_name} refresh token")),
        ));
    }
    let now = rfc3339_now();
    let mut oauth_tenant = json!({
        "strategy": "paperclip_cloud_connector",
        "accessTokenExpiresAt": credentials.get("accessTokenExpiresAt"),
        "scopes": granted_scopes,
        "consentedAt": now,
        "tokenType": credentials.get("tokenType"),
    });
    if !requested_scopes.is_empty() {
        oauth_tenant["requestedScopes"] = json!(requested_scopes);
    }
    if credentials.get("refreshTokenExpiresAt").is_some() {
        oauth_tenant["refreshTokenExpiresAt"] =
            credentials.get("refreshTokenExpiresAt").cloned().unwrap();
    }
    if credentials.get("accessTokenExpiresAt").is_some() {
        oauth_tenant["refreshedAt"] = json!(now);
    }
    let tenant = json!({
        "name": provider_name,
        "externalId": credentials.get("subject"),
        "oauth": oauth_tenant,
    });
    let refs_json = Value::Array(refs.clone()).to_string();
    let saved_grant_id = match existing_grant {
        Some(g) => {
            // Agent reauthorization: delegation cleanup on change.
            if g.kind == "agent" {
                let prev_external = json_object(&g.provider_tenant)
                    .get("externalId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let account_changed = prev_external.is_some()
                    && credentials.get("subject").and_then(Value::as_str)
                        != prev_external.as_deref();
                let authorizer_changed =
                    g.created_by_user_id.as_deref() != Some(authorizing_user_id.as_str());
                if account_changed || authorizer_changed {
                    let delegations = state
                        .store
                        .list_connection_grant_delegations(
                            row.company_id,
                            std::slice::from_ref(&g.id),
                        )
                        .await
                        .map_err(ApiError::from)?;
                    for d in delegations {
                        let _ = state
                            .store
                            .delete_connection_grant_delegation(
                                row.company_id,
                                row.id,
                                &g.id,
                                &d.id,
                                &authorizing_user_id,
                            )
                            .await;
                    }
                }
            }
            state
                .store
                .complete_connection_grant(
                    row.company_id,
                    &g.id,
                    &tenant.to_string(),
                    &refs_json,
                    None,
                    &now,
                )
                .await
                .map_err(ApiError::from)?;
            g.id.clone()
        }
        None => {
            let created = state
                .store
                .insert_connection_grant(
                    row.company_id,
                    row.id,
                    grant_kind,
                    if personal {
                        state_row.subject_user_id.as_deref()
                    } else {
                        None
                    },
                    if agent_policy {
                        state_row.subject_agent_id.as_deref()
                    } else {
                        None
                    },
                    &tenant.to_string(),
                    &refs_json,
                    grant_kind == "organization",
                    Some(&authorizing_user_id),
                    None,
                    &now,
                )
                .await
                .map_err(ApiError::from)?;
            created.id.clone()
        }
    };
    consume_state_now(state, &state_raw, state_row).await?;
    // Connection stamp: draft stays draft+disabled (critic correction).
    let was_draft = row.status == "draft";
    let mut new_config = config.clone();
    let gallery_slug = crate::routes_tool_gallery::find_gallery_app(
        config
            .get("sourceTemplateKey")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    )
    .and_then(|a| a.get("slug").and_then(Value::as_str).map(str::to_owned));
    {
        let oauth = new_config
            .entry("oauth".to_string())
            .or_insert_with(|| json!({}));
        if let Some(obj) = oauth.as_object_mut() {
            obj.insert("strategy".into(), json!("paperclip_cloud_connector"));
            obj.insert("provider".into(), json!(gallery_slug));
            obj.insert("connectorProfile".into(), json!(profile_id));
            obj.insert(
                "connectorSubjectUserId".into(),
                json!(state_row.subject_user_id),
            );
            obj.insert(
                "connectorSubjectAgentId".into(),
                json!(state_row.subject_agent_id),
            );
            obj.insert("resource".into(), json!(config.get("url")));
            obj.insert("scopes".into(), json!(definition_scopes));
            obj.insert("connectedAt".into(), json!(now));
        }
    }
    let config_json = Value::Object(new_config).to_string();
    let (cred_refs_patch, secret_refs_patch) = if personal || agent_policy {
        let kept: Vec<Value> = serde_json::from_str::<Value>(&row.credential_secret_refs)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
            .into_iter()
            .filter(|r| {
                !matches!(
                    r.get("configPath").and_then(Value::as_str),
                    Some("oauth.access_token") | Some("oauth.refresh_token")
                )
            })
            .collect();
        (None, Some(Value::Array(kept).to_string()))
    } else {
        let kept: Vec<Value> = serde_json::from_str::<Value>(&row.credential_refs)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.get("name").and_then(Value::as_str) != Some("oauth.access_token"))
            .collect();
        let mut kept = kept;
        kept.push(json!({
            "name": "oauth.access_token",
            "secretId": access_sid.to_string(),
            "version": "latest",
            "placement": "header",
            "key": "Authorization",
            "prefix": "Bearer ",
        }));
        (
            Some(Value::Array(kept).to_string()),
            Some(refs_json.clone()),
        )
    };
    let updated = state
        .store
        .update_tool_connection(
            row.company_id,
            row.id,
            &paperclip_db::ToolConnectionPatch {
                name: None,
                status: Some(if was_draft {
                    "draft".to_string()
                } else {
                    "active".to_string()
                }),
                enabled: Some(!was_draft),
                agent_instructions: None,
                config: Some(config_json.clone()),
                transport_config: Some(config_json),
                credential_refs: cred_refs_patch,
                credential_secret_refs: secret_refs_patch,
                credential_policy: None,
            },
        )
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("Tool connection not found"))?;
    if let Ok(Some(app)) = state
        .store
        .get_tool_application(row.company_id, updated.application_id)
        .await
    {
        let _ = state
            .store
            .update_tool_application(
                row.company_id,
                app.id,
                &paperclip_db::ToolApplicationPatch {
                    name: None,
                    description: None,
                    plugin_id: None,
                    owner_agent_id: None,
                    owner_user_id: None,
                    status: Some(if was_draft {
                        "draft".to_string()
                    } else {
                        "active".to_string()
                    }),
                    metadata: None,
                },
            )
            .await;
    }
    // Probe + catalog with the Bearer token (OD-8 simplified).
    let server_url = json_object(&updated.config)
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let allow_private = ssrf::allow_private_for(&state.config);
    let catalog = match crate::routes_tool_machine_signin::probe_with_token(
        &server_url,
        &access_token,
        allow_private,
    )
    .await
    {
        Ok(tools) => match state
            .store
            .get_tool_application(row.company_id, updated.application_id)
            .await
        {
            Ok(Some(app)) => insert_catalog_entries(state, row.company_id, &app, &updated, &tools)
                .await
                .unwrap_or_default(),
            _ => Vec::new(),
        },
        Err(_) => Vec::new(),
    };
    let application = state
        .store
        .get_tool_application(row.company_id, updated.application_id)
        .await
        .map_err(ApiError::from)?;
    let _ = saved_grant_id;
    Ok(json!({
        "connectionId": updated.id.to_string(),
        "application": application.as_ref().map(crate::routes_tool_gallery::application_projection).unwrap_or(Value::Null),
        "connection": connection_projection(&updated),
        "catalog": catalog,
        "actions": {"readOnly": false, "canMakeChanges": true},
        "suggestedDefaults": {"access": "all_agents", "askFirstRiskLevels": []},
        "auth": null,
        "_provider": provider,
    }))
}

// ---------------------------------------------------------------------------
// Vercel Connect callback + mint (SDK-equivalent HTTP transport)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct VercelCallbackQuery {
    state: Option<String>,
    error: Option<String>,
}

struct VercelCredential {
    connector_id: String,
    connector_uid: String,
    service: String,
    principal_mode: String,
    header_name: String,
    header_prefix: Option<String>,
    scopes: Vec<String>,
}

fn vercel_credential_for(
    row: &paperclip_db::ToolConnectionRow,
) -> Result<VercelCredential, ApiError> {
    if row.credential_source != "vercel_connect" {
        return Err(ApiError::validation(
            "This connection does not use Vercel Connect",
        ));
    }
    let Some(raw) = &row.external_credential else {
        return Err(ApiError::validation(
            "This connection does not use Vercel Connect",
        ));
    };
    let value: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    let get = |k: &str| {
        value
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    Ok(VercelCredential {
        connector_id: get("connectorId"),
        connector_uid: get("connectorUid"),
        service: get("service"),
        principal_mode: get("principalMode"),
        header_name: get("headerName"),
        header_prefix: value
            .get("headerPrefix")
            .and_then(Value::as_str)
            .map(str::to_owned),
        scopes: value
            .get("scopes")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
    })
}

fn vercel_subject_id(
    company_id: Uuid,
    connection_id: Uuid,
    grant_kind: &str,
    subject_user_id: Option<&str>,
) -> String {
    let instance_id = env_get("PAPERCLIP_INSTANCE_ID")
        .or_else(|| env_get("PAPERCLIP_DEPLOYMENT_ID"))
        .unwrap_or_else(|| "paperclip-instance".to_string());
    let subject_part = match (grant_kind, subject_user_id) {
        ("user", Some(u)) => u.to_string(),
        ("user", None) => "missing-user".to_string(),
        _ => "organization".to_string(),
    };
    let joined = [
        instance_id.as_str(),
        &company_id.to_string(),
        &connection_id.to_string(),
        grant_kind,
        subject_part.as_str(),
    ]
    .join("\0");
    let hash = Sha256::digest(joined.as_bytes());
    format!(
        "pc_{}",
        &b64url_encode(&hash)[..43.min(b64url_encode(&hash).len())]
    )
}

fn vercel_api_base() -> String {
    if let Some(base) = env_get("PAPERCLIP_VERCEL_CONNECT_BASE_URL") {
        return base.trim_end_matches('/').to_string();
    }
    match env_get("VERCEL_REGION") {
        Some(region) => format!("https://api-{region}.vercel.com"),
        None => "https://api.vercel.com".to_string(),
    }
}

fn vercel_bearer() -> Option<String> {
    env_get("VERCEL_OIDC_TOKEN").or_else(|| env_get("PAPERCLIP_VERCEL_CONNECT_ACCESS_TOKEN"))
}

struct VercelToken {
    token: String,
    token_id: Option<String>,
    expires_at_ms: i64,
    connector_id: String,
    connector_uid: String,
    installation_id: Option<String>,
    tenant_id: Option<String>,
}

fn vercel_mint_error(status: u16, body: &Value) -> ApiError {
    let code = body
        .get("error")
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    match code {
        "no_token" | "user_authorization_required" => {
            ApiError::conflict("This Vercel Connect identity needs authorization.")
        }
        "client_installation_required" | "connector_installation_required" => ApiError::conflict(
            "This connector must be installed or attached in Vercel before Paperclip can use it.",
        ),
        _ if status == 401 || status == 403 => {
            ApiError::internal("Vercel Connect authentication failed.")
        }
        _ if status == 404 => ApiError::validation("Vercel Connect connector was not found."),
        _ => ApiError::internal("Vercel Connect could not complete the credential request."),
    }
}

async fn vercel_mint(
    state: &AppState,
    credential: &VercelCredential,
    subject: Value,
    installation_id: Option<&str>,
    resources: Option<Vec<String>>,
) -> Result<VercelToken, ApiError> {
    let Some(bearer) = vercel_bearer() else {
        return Err(ApiError::internal(
            "Vercel Connect is not configured on this Paperclip instance.",
        ));
    };
    let mut params = json!({
        "subject": subject,
        "scopes": credential.scopes,
    });
    if let Some(resources) = resources {
        params["resources"] = json!(resources);
    }
    if let Some(inst) = installation_id {
        params["installationId"] = json!(inst);
    }
    let endpoint = format!(
        "{}/v1/connect/token/{}",
        vercel_api_base().trim_end_matches('/'),
        credential.connector_uid.replace('/', "%2F")
    );
    let allow_private = ssrf::allow_private_for(&state.config);
    let guarded = ssrf::guard_remote_endpoint(&endpoint, allow_private).await?;
    let client = ssrf::pinned_client(&guarded)?;
    let url = guarded.url.clone();
    let (status, _, raw) = ssrf::guarded_request(
        &client,
        reqwest::Method::POST,
        &url,
        &[
            (
                reqwest::header::HeaderName::from_static("authorization"),
                reqwest::header::HeaderValue::from_str(&format!("Bearer {bearer}"))
                    .map_err(|_| ApiError::internal("bad bearer"))?,
            ),
            (
                reqwest::header::HeaderName::from_static("content-type"),
                reqwest::header::HeaderValue::from_static("application/json"),
            ),
            (
                reqwest::header::HeaderName::from_static("accept"),
                reqwest::header::HeaderValue::from_static("application/json"),
            ),
        ],
        Some(params.to_string()),
        512 * 1024,
    )
    .await?;
    let parsed: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        return Err(vercel_mint_error(status, &parsed));
    }
    let connector = parsed.get("connector").cloned().unwrap_or(Value::Null);
    Ok(VercelToken {
        token: parsed
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        token_id: parsed
            .get("tokenId")
            .and_then(Value::as_str)
            .map(str::to_owned),
        expires_at_ms: parsed.get("expiresAt").and_then(Value::as_i64).unwrap_or(0),
        connector_id: connector
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        connector_uid: connector
            .get("uid")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        installation_id: parsed
            .get("installationId")
            .and_then(Value::as_str)
            .map(str::to_owned),
        tenant_id: parsed
            .get("tenantId")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

fn strip_vercel_public_ref(value: &Value) -> Value {
    let mut out = value.clone();
    if let Some(obj) = out.as_object_mut() {
        obj.remove("subjectId");
    }
    out
}

async fn vercel_callback_inner(
    state: &AppState,
    headers: &HeaderMap,
    query: &VercelCallbackQuery,
    actor: &Actor,
) -> Result<Response, ApiError> {
    require_board(actor)?;
    let state_raw = query.state.clone().unwrap_or_default();
    let html = accepts_html(headers);
    let peeked = if state_raw.is_empty() {
        None
    } else {
        peek_state(state, &state_raw).await?
    };
    if peeked.is_none() && html {
        return Ok((
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
            connection_intent_html("failed", None),
        )
            .into_response());
    }
    let Some(state_row) = peeked else {
        return Err(ApiError::bad_request(
            "Invalid or expired Vercel Connect state",
        ));
    };
    let membership = board_membership(state, actor, state_row.company_id).await?;
    let row = state
        .store
        .get_tool_connection_in_company(state_row.company_id, state_row.connection_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("Tool connection not found"))?;
    assert_access_branch(state, actor, &membership, &row, &state_row.subject_user_id).await?;
    let is_intent = state_row.interaction_id.is_some();
    let prefix = state
        .store
        .get_company(state_row.company_id)
        .await
        .map(|c| c.issue_prefix)
        .unwrap_or_default();

    match complete_vercel_callback(state, actor, &state_row, &row, query).await {
        Ok(result) => {
            let _ = log_activity(
                state,
                row.company_id,
                &membership.user_id,
                "tool_app.oauth_connected",
                "tool_connection",
                &row.id.to_string(),
                json!({
                    "applicationId": row.application_id.to_string(),
                    "catalogEntryCount": result.get("catalog").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
                    "provider": "vercel_connect",
                }),
            )
            .await;
            if html && is_intent {
                return Ok((
                    StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    connection_intent_html("connected", None),
                )
                    .into_response());
            }
            if html {
                let location = format!("{}?success=1", permissions_path(&prefix, row.id));
                return Ok((
                    StatusCode::SEE_OTHER,
                    [(axum::http::header::LOCATION, location)],
                )
                    .into_response());
            }
            Ok(Json(result).into_response())
        }
        Err(err) => {
            if !html {
                return Err(err);
            }
            let denied = query.error.as_deref() == Some("access_denied");
            let code = if denied {
                "oauth_authorization_denied"
            } else {
                "vercel_connect_callback_failed"
            };
            let _ = log_activity(
                state,
                row.company_id,
                &membership.user_id,
                "tool_app.oauth_failed",
                "tool_connection",
                &row.id.to_string(),
                json!({"code": code, "provider": "vercel_connect"}),
            )
            .await;
            if is_intent {
                let outcome = if denied { "declined" } else { "failed" };
                return Ok((
                    StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    connection_intent_html(outcome, None),
                )
                    .into_response());
            }
            let location = oauth_recovery_path(&row, &prefix, "failed", code);
            Ok((
                StatusCode::SEE_OTHER,
                [(axum::http::header::LOCATION, location)],
            )
                .into_response())
        }
    }
}

async fn complete_vercel_callback(
    state: &AppState,
    actor: &Actor,
    state_row: &paperclip_db::ToolOauthStateRow,
    row: &paperclip_db::ToolConnectionRow,
    query: &VercelCallbackQuery,
) -> Result<Value, ApiError> {
    // Validate (actor mismatch does NOT burn), then consume.
    validate_state(state_row, actor)?;
    let state_raw = query.state.clone().unwrap_or_default();
    consume_state_now(state, &state_raw, state_row).await?;
    if state_row.code_verifier_enc != "vercel-connect" {
        return Err(ApiError::bad_request(
            "OAuth state does not belong to a Vercel Connect flow",
        ));
    }
    if query.error.is_some() {
        return Err(ApiError::bad_request(
            "Vercel Connect authorization did not complete. Start a new authorization to try again.",
        ));
    }
    if vercel_bearer().is_none() {
        return Err(ApiError::internal(
            "Vercel Connect is not configured on this Paperclip instance.",
        ));
    }
    let credential = vercel_credential_for(row)?;
    if credential.principal_mode != "user" || row.auth_kind != "oauth" {
        return Err(ApiError::bad_request(
            "Vercel Connect callback does not match this connection",
        ));
    }
    // Membership recheck BEFORE mint.
    let subject_user = state_row.subject_user_id.clone();
    if let Some(subject) = &subject_user {
        let m = state
            .store
            .find_membership(row.company_id, "user", subject)
            .await
            .map_err(ApiError::from)?;
        let (status, role) = match &m {
            Some(v) => (
                v.get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                v.get("membershipRole")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            ),
            None => (String::new(), String::new()),
        };
        if status != "active" || role == "viewer" {
            return Err(ApiError::forbidden(
                "Your company membership no longer permits connection changes. Restore non-viewer access before authorizing this connection.",
            ));
        }
    }
    let grant_kind = if subject_user.is_some() {
        "user"
    } else {
        "organization"
    };
    let subject_id = vercel_subject_id(row.company_id, row.id, grant_kind, subject_user.as_deref());
    let subject = json!({"type": "user", "id": subject_id});
    let grants = state
        .store
        .list_tool_connection_grants(row.company_id, row.id)
        .await
        .map_err(ApiError::from)?;
    let existing_grant = grants.iter().find(|g| {
        if grant_kind == "user" {
            g.kind == "user" && g.subject_user_id == subject_user
        } else {
            g.kind == "organization" && g.is_default
        }
    });
    let existing_installation = existing_grant
        .and_then(|g| g.external_credential.clone())
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| {
            v.get("installationId")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    let config_now = json_object(&row.config);
    let server_url = config_now
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let resources = reqwest::Url::parse(&server_url).ok().map(|mut u| {
        u.set_query(None);
        u.set_fragment(None);
        u.to_string()
    });
    let token = vercel_mint(
        state,
        &credential,
        subject,
        existing_installation.as_deref(),
        resources.map(|r| vec![r]),
    )
    .await?;
    if token.connector_id != credential.connector_id
        && token.connector_uid != credential.connector_uid
    {
        return Err(ApiError::internal(
            "Vercel Connect returned a token for a different connector.",
        ));
    }
    let now = rfc3339_now();
    let expires_iso = chrono_offset_iso(token.expires_at_ms);
    let mut external = json!({
        "provider": "vercel_connect",
        "subjectType": credential.principal_mode,
        "subjectId": subject_id,
        "expiresAt": expires_iso,
        "lastVerifiedAt": now,
    });
    if let Some(inst) = existing_installation.or(token.installation_id.clone()) {
        external["installationId"] = json!(inst);
    }
    if let Some(tenant) = &token.tenant_id {
        external["tenantId"] = json!(tenant);
    }
    if let Some(tid) = &token.token_id {
        external["tokenId"] = json!(tid);
    }
    let tenant = match &token.tenant_id {
        Some(t) => json!({"name": credential.service, "externalId": t}),
        None => json!({"name": credential.service}),
    };
    match existing_grant {
        Some(g) => {
            state
                .store
                .complete_connection_grant(
                    row.company_id,
                    &g.id,
                    &tenant.to_string(),
                    "[]",
                    Some(&external.to_string()),
                    &now,
                )
                .await
                .map_err(ApiError::from)?;
        }
        None => {
            state
                .store
                .insert_connection_grant(
                    row.company_id,
                    row.id,
                    grant_kind,
                    subject_user.as_deref(),
                    None,
                    &tenant.to_string(),
                    "[]",
                    grant_kind == "organization",
                    Some(&actor_user(actor).unwrap_or_default()),
                    None,
                    &now,
                )
                .await
                .map_err(ApiError::from)?;
            // insert_connection_grant cannot stamp the external column;
            // complete it in the follow-up UPDATE.
            let grants2 = state
                .store
                .list_tool_connection_grants(row.company_id, row.id)
                .await
                .map_err(ApiError::from)?;
            if let Some(g) = grants2.iter().find(|g| {
                (grant_kind == "user" && g.kind == "user" && g.subject_user_id == subject_user)
                    || (grant_kind == "organization" && g.kind == "organization" && g.is_default)
            }) {
                state
                    .store
                    .complete_connection_grant(
                        row.company_id,
                        &g.id,
                        &tenant.to_string(),
                        "[]",
                        Some(&external.to_string()),
                        &now,
                    )
                    .await
                    .map_err(ApiError::from)?;
            }
        }
    }
    // Connection ALWAYS activates; refs cleared (route-layer gate kept).
    let mut new_config = config_now.clone();
    {
        let oauth = new_config
            .entry("oauth".to_string())
            .or_insert_with(|| json!({}));
        if let Some(obj) = oauth.as_object_mut() {
            obj.insert("connectedAt".into(), json!(now));
        }
    }
    let config_json = Value::Object(new_config).to_string();
    let updated = state
        .store
        .update_tool_connection(
            row.company_id,
            row.id,
            &paperclip_db::ToolConnectionPatch {
                name: None,
                status: Some("active".to_string()),
                enabled: Some(true),
                agent_instructions: None,
                config: Some(config_json.clone()),
                transport_config: Some(config_json),
                credential_refs: Some("[]".to_string()),
                credential_secret_refs: Some("[]".to_string()),
                credential_policy: None,
            },
        )
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("Tool connection not found"))?;
    if let Ok(Some(app)) = state
        .store
        .get_tool_application(row.company_id, updated.application_id)
        .await
    {
        let _ = state
            .store
            .update_tool_application(
                row.company_id,
                app.id,
                &paperclip_db::ToolApplicationPatch {
                    name: None,
                    description: None,
                    plugin_id: None,
                    owner_agent_id: None,
                    owner_user_id: None,
                    status: Some("active".to_string()),
                    metadata: None,
                },
            )
            .await;
    }
    // Gallery entry must exist (TS post-activation 400).
    let source_template = json_object(&updated.config)
        .get("sourceTemplateKey")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if crate::routes_tool_gallery::find_gallery_app(&source_template).is_none()
        && !source_template.is_empty()
    {
        return Err(ApiError::bad_request(
            "Vercel Connect connection is missing its reviewed app definition",
        ));
    }
    // Probe + catalog with the minted header credential.
    let header_name = credential.header_name.clone();
    let header_value = format!(
        "{}{}",
        credential.header_prefix.as_deref().unwrap_or_default(),
        token.token
    );
    let allow_private = ssrf::allow_private_for(&state.config);
    let catalog = match probe_with_header(
        state,
        &server_url,
        &header_name,
        &header_value,
        allow_private,
    )
    .await
    {
        Ok(tools) => match state
            .store
            .get_tool_application(row.company_id, updated.application_id)
            .await
        {
            Ok(Some(app)) => insert_catalog_entries(state, row.company_id, &app, &updated, &tools)
                .await
                .unwrap_or_default(),
            _ => Vec::new(),
        },
        Err(_) => Vec::new(),
    };
    let application = state
        .store
        .get_tool_application(row.company_id, updated.application_id)
        .await
        .map_err(ApiError::from)?;
    let mut connection_view = connection_projection(&updated);
    if let Some(obj) = connection_view.as_object_mut() {
        obj.insert(
            "externalCredential".into(),
            strip_vercel_public_ref(&external),
        );
    }
    Ok(json!({
        "connectionId": updated.id.to_string(),
        "application": application.as_ref().map(crate::routes_tool_gallery::application_projection).unwrap_or(Value::Null),
        "connection": connection_view,
        "catalog": catalog,
        "actions": {"readOnly": false, "canMakeChanges": true},
        "suggestedDefaults": {"access": "all_agents", "askFirstRiskLevels": []},
        "auth": null,
    }))
}

async fn probe_with_header(
    state: &AppState,
    server_url: &str,
    header_name: &str,
    header_value: &str,
    allow_private: bool,
) -> Result<Vec<Value>, ApiError> {
    let _ = state;
    let endpoint = ssrf::guard_remote_endpoint(server_url, allow_private).await?;
    let headers = vec![(header_name.to_string(), header_value.to_string())];
    match crate::routes_tool_gallery::mcp_probe_tools(&endpoint, &headers).await? {
        crate::routes_tool_gallery::ProbeOutcome::Tools { tools, .. } => Ok(tools),
        crate::routes_tool_gallery::ProbeOutcome::AuthChallenge { .. } => Err(
            ApiError::validation("The server rejected the access token."),
        ),
    }
}

fn chrono_offset_iso(ms: i64) -> String {
    // milliseconds → RFC3339 (UTC), reusing the days-from-civil core.
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86400);
    let tod = secs.rem_euclid(86400);
    let (h, mi, s) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{millis:03}Z")
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

async fn cloud_callback_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CloudCallbackQuery>,
    actor: Actor,
) -> Result<Response, ApiError> {
    cloud_callback_inner(&state, &headers, &query, &actor).await
}

async fn vercel_callback_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<VercelCallbackQuery>,
    actor: Actor,
) -> Result<Response, ApiError> {
    vercel_callback_inner(&state, &headers, &query, &actor).await
}

// ---------------------------------------------------------------------------
// W3-13: Cloud control assertion verifier + connector event wake
// (TS middleware/cloud-control.ts + services/cloud-runtime-identity.ts)
// ---------------------------------------------------------------------------

const CLOUD_CONTROL_HEADER: &str = "x-paperclip-cloud-control";
const CLOUD_CONTROL_AUDIENCE: &str = "paperclip-cloud-control/v1";
const CLOUD_CONTROL_JWS_TYPE: &str = "paperclip-cloud-control+jwt";
const CLOUD_RUNTIME_ISSUER: &str = "paperclip-cloud";
const CLOUD_CONTROL_MAX_LIFETIME_SECONDS: i64 = 5 * 60;
const MAX_CLOCK_SKEW_SECONDS: i64 = 30;
const WAKE_ACTION: &str = "connector-events:wake";

const CLOUD_CONTROL_ACTIONS: &[&str] = &[
    "ephemeral-enrollment:prepare",
    "ephemeral-enrollment:eligibility",
    "ephemeral-enrollment:migrate",
    "task-drain:read",
    "task-drain:read-body",
    "task-drain:start",
    "task-drain:stop",
    "lifecycle:read",
    "lifecycle:unarchive-primary",
    "connector-events:wake",
    "mcp-device:mint",
    "mcp-dot:principal",
];

fn replay_fence() -> &'static std::sync::Mutex<std::collections::HashMap<String, i64>> {
    static FENCE: OnceLock<std::sync::Mutex<std::collections::HashMap<String, i64>>> =
        OnceLock::new();
    FENCE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

#[allow(dead_code)]
pub(crate) fn reset_cloud_control_replay_fence_for_tests() {
    replay_fence().lock().expect("fence").clear();
}

fn consume_control_request_id(request_id: &str, exp_seconds: i64, now_ms: i64) -> bool {
    let mut fence = replay_fence().lock().expect("fence lock");
    fence.retain(|_, expires_at_ms| *expires_at_ms > now_ms);
    if fence.contains_key(request_id) {
        return false;
    }
    fence.insert(request_id.to_string(), exp_seconds * 1000);
    true
}

fn cloud_runtime_public_key_for_kid(kid: &str) -> Result<[u8; 32], String> {
    let raw = env_get("PAPERCLIP_CLOUD_RUNTIME_IDENTITY_JWKS")
        .ok_or_else(|| "PAPERCLIP_CLOUD_RUNTIME_IDENTITY_JWKS is not configured".to_string())?;
    let parsed: Value = serde_json::from_str(&raw)
        .map_err(|_| "PAPERCLIP_CLOUD_RUNTIME_IDENTITY_JWKS is invalid".to_string())?;
    let keys = parsed
        .get("keys")
        .and_then(Value::as_array)
        .ok_or_else(|| "PAPERCLIP_CLOUD_RUNTIME_IDENTITY_JWKS is invalid".to_string())?;
    let matches: Vec<&Value> = keys
        .iter()
        .filter(|k| k.get("kid").and_then(Value::as_str) == Some(kid))
        .collect();
    if matches.len() != 1 {
        return Err("Cloud runtime identity uses an unknown signing key".to_string());
    }
    let jwk = matches[0];
    let x = jwk.get("x").and_then(Value::as_str).unwrap_or_default();
    if jwk.get("kty").and_then(Value::as_str) != Some("OKP")
        || jwk.get("crv").and_then(Value::as_str) != Some("Ed25519")
        || jwk.get("use").and_then(Value::as_str) != Some("sig")
        || jwk.get("alg").and_then(Value::as_str) != Some("EdDSA")
        || x.is_empty()
        || jwk.get("d").is_some()
    {
        return Err("Cloud runtime identity signing key is invalid".to_string());
    }
    let bytes = b64url_decode(x)
        .map_err(|_| "Cloud runtime identity signing key is invalid".to_string())?;
    if bytes.len() != 32 {
        return Err("Cloud runtime identity signing key is invalid".to_string());
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(crate) struct CloudControlClaims {
    pub action: String,
    pub request_id: String,
    pub subject: String,
}

/// TS verifyCloudControlAssertion for expected_action, error strings
/// verbatim. Consumes the replay fence LAST.
pub(crate) fn verify_cloud_control_assertion(
    compact_jws: &str,
    expected_action: &str,
) -> Result<CloudControlClaims, String> {
    let parts: Vec<&str> = compact_jws.split('.').collect();
    if parts.len() != 3 || parts.iter().any(|p| p.is_empty()) {
        return Err("Cloud control assertion is not a compact JWS".to_string());
    }
    let header: Value = b64url_decode(parts[0])
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or_else(|| "Cloud control protected header is invalid".to_string())?;
    let kid = header
        .get("kid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if header.get("alg").and_then(Value::as_str) != Some("EdDSA")
        || header.get("typ").and_then(Value::as_str) != Some(CLOUD_CONTROL_JWS_TYPE)
        || kid.is_empty()
    {
        return Err("Cloud control protected header is invalid".to_string());
    }
    let public_raw = cloud_runtime_public_key_for_kid(kid)?;
    let signature =
        b64url_decode(parts[2]).map_err(|_| "Cloud control signature is invalid".to_string())?;
    let signing_input = format!("{}.{}", parts[0], parts[1]);
    if !crate::cloud_crypto::ed25519_verify(&public_raw, signing_input.as_bytes(), &signature) {
        return Err("Cloud control signature is invalid".to_string());
    }
    let payload: Value = b64url_decode(parts[1])
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or_else(|| "Cloud control claims are incomplete".to_string())?;
    let sub = payload
        .get("sub")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let action = payload
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let request_id = payload
        .get("requestId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let iat = payload.get("iat").and_then(Value::as_i64);
    let exp = payload.get("exp").and_then(Value::as_i64);
    let shape_ok = payload.get("v").and_then(Value::as_i64) == Some(1)
        && payload.get("iss").and_then(Value::as_str) == Some(CLOUD_RUNTIME_ISSUER)
        && payload.get("aud").and_then(Value::as_str) == Some(CLOUD_CONTROL_AUDIENCE)
        && payload.get("sub").is_some_and(Value::is_string)
        && payload.get("action").is_some_and(Value::is_string)
        && payload.get("requestId").is_some_and(Value::is_string)
        && payload
            .get("iat")
            .and_then(Value::as_f64)
            .is_some_and(|f| f.fract() == 0.0)
        && payload
            .get("exp")
            .and_then(Value::as_f64)
            .is_some_and(|f| f.fract() == 0.0);
    if !shape_ok {
        return Err("Cloud control claims are incomplete".to_string());
    }
    let (iat, exp) = (iat.unwrap(), exp.unwrap());
    let stack_id = env_get("PAPERCLIP_CLOUD_STACK_ID").unwrap_or_default();
    if stack_id.is_empty() || sub != stack_id {
        return Err("Cloud control assertion stack does not match this instance".to_string());
    }
    if !CLOUD_CONTROL_ACTIONS.contains(&action.as_str()) || action != expected_action {
        return Err("Cloud control assertion does not authorize this action".to_string());
    }
    if request_id.is_empty() || request_id.trim() != request_id || request_id.len() > 256 {
        return Err("Cloud control assertion request id is invalid".to_string());
    }
    let now_seconds = now_unix();
    if exp <= now_seconds
        || iat > now_seconds + MAX_CLOCK_SKEW_SECONDS
        || exp <= iat
        || exp - iat > CLOUD_CONTROL_MAX_LIFETIME_SECONDS
    {
        return Err("Cloud control assertion is expired or has an invalid lifetime".to_string());
    }
    // Non-task-drain actions reject body binding claims (wake included).
    if payload.get("bodySha256").is_some() {
        return Err("Cloud body binding requires task-drain:read-body".to_string());
    }
    if payload.get("idleCapabilities").is_some() {
        return Err("Idle capabilities require task-drain:read".to_string());
    }
    // Consumed LAST, only after every other check passed.
    if !consume_control_request_id(
        &request_id,
        exp + MAX_CLOCK_SKEW_SECONDS,
        now_seconds * 1000,
    ) {
        return Err("Cloud control assertion has already been used".to_string());
    }
    Ok(CloudControlClaims {
        action,
        request_id,
        subject: sub,
    })
}

// Receiver slot (TS connection-event-wake.ts WeakMap; OD-4/D2 process-global).
type WakeReceiver = std::sync::Arc<dyn Fn() + Send + Sync>;

fn wake_receiver_slot() -> &'static std::sync::Mutex<Option<WakeReceiver>> {
    static SLOT: OnceLock<std::sync::Mutex<Option<WakeReceiver>>> = OnceLock::new();
    SLOT.get_or_init(|| std::sync::Mutex::new(None))
}

#[allow(dead_code)]
pub(crate) fn register_connection_event_wake(
    wake: std::sync::Arc<dyn Fn() + Send + Sync>,
) -> impl Fn() {
    *wake_receiver_slot().lock().expect("slot") = Some(wake.clone());
    move || {
        let mut slot = wake_receiver_slot().lock().expect("slot");
        if matches!(&*slot, Some(existing) if std::sync::Arc::ptr_eq(existing, &wake)) {
            *slot = None;
        }
    }
}

#[allow(dead_code)]
pub(crate) fn has_connection_event_wake_receiver() -> bool {
    wake_receiver_slot().lock().expect("slot").is_some()
}

fn wake_connection_events() -> Result<bool, ApiError> {
    let receiver = wake_receiver_slot().lock().expect("slot").clone();
    let Some(receiver) = receiver else {
        return Ok(false);
    };
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| receiver()))
        .map_err(|_| ApiError::internal("connector event wake failed"))?;
    Ok(true)
}

async fn connector_events_wake_route(
    State(_state): State<AppState>,
    headers: HeaderMap,
    method: axum::http::Method,
) -> Result<Response, ApiError> {
    let assertion = headers
        .get(CLOUD_CONTROL_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty());
    if method != axum::http::Method::POST {
        return Err(match assertion {
            Some(_) => ApiError::bad_request("cloud_control_wrong_endpoint"),
            None => ApiError::not_found("Not found"),
        });
    }
    let Some(compact_jws) = assertion else {
        return Err(ApiError::forbidden("cloud_control_required"));
    };
    verify_cloud_control_assertion(compact_jws, WAKE_ACTION)
        .map_err(|_| ApiError::unauthorized("invalid_cloud_control_assertion"))?;
    if !wake_connection_events()? {
        return Ok((
            StatusCode::SERVICE_UNAVAILABLE,
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            Json(json!({"error": "connection_event_receiver_unavailable"})),
        )
            .into_response());
    }
    Ok((
        StatusCode::ACCEPTED,
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(json!({"accepted": true})),
    )
        .into_response())
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/instance/connector-events/wake",
            axum::routing::any(connector_events_wake_route),
        )
        .route(
            "/api/tools/oauth/cloud-connector/enrollment",
            get(enrollment_status_route).post(enrollment_start_route),
        )
        .route(
            "/api/tools/oauth/cloud-connector/enrollment-callback",
            get(enrollment_callback_route),
        )
        .route(
            "/api/tools/oauth/cloud-connector/callback",
            get(cloud_callback_route),
        )
        .route(
            "/api/tools/oauth/paperclip-id/callback",
            get(cloud_callback_route),
        )
        .route(
            "/api/tools/vercel-connect/callback",
            get(vercel_callback_route),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use paperclip_db::{NewToolApplicationFull, NewToolConnection, NewToolOauthState, Store};
    use std::io::{Read as _, Write as _};
    use std::sync::Mutex as StdMutex;

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-w312-route-test-{}-{}",
            std::process::id(),
            Uuid::now_v7()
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
                &format!("{}-{}@x.io", tag.to_lowercase(), Uuid::now_v7()),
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

    fn owner_board(user_id: Uuid, memberships: Vec<Uuid>) -> Actor {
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

    fn admin_board(user_id: Uuid, memberships: Vec<Uuid>) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: true,
            memberships,
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    async fn respond<F: std::future::Future<Output = Result<Response, ApiError>>>(
        fut: F,
    ) -> (StatusCode, Value) {
        let response = match fut.await {
            Ok(r) => r,
            Err(e) => e.into_response(),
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

    #[derive(Default)]
    struct StubShared {
        origin: StdMutex<String>,
        seal_pub: StdMutex<String>,
        instance_id: StdMutex<String>,
        last_claim_body: StdMutex<String>,
    }

    fn spawn_stub(shared: std::sync::Arc<StubShared>) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let base = format!("http://127.0.0.1:{port}");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let shared = shared.clone();
                let base = base.clone();
                std::thread::spawn(move || {
                    let mut buf = vec![0u8; 65536];
                    let mut received: Vec<u8> = Vec::new();
                    loop {
                        match stream.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                received.extend_from_slice(&buf[..n]);
                                let text = String::from_utf8_lossy(&received);
                                if let Some(idx) = text.find("\r\n\r\n") {
                                    let head = &text[..idx];
                                    let body_len: usize = head
                                        .lines()
                                        .find_map(|line| {
                                            line.to_lowercase()
                                                .strip_prefix("content-length:")
                                                .and_then(|v| v.trim().parse().ok())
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
                    let first = text.lines().next().unwrap_or_default().to_string();
                    let (status, payload): (u16, String) = if first
                        .contains("/v1/connector/enrollments")
                    {
                        let split = text.find("\r\n\r\n").unwrap_or(text.len());
                        if let Ok(v) = serde_json::from_str::<Value>(&text[split + 4..]) {
                            *shared.origin.lock().unwrap() = v
                                .get("origin")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            *shared.seal_pub.lock().unwrap() = v
                                .get("sealPublicKey")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            *shared.instance_id.lock().unwrap() = v
                                .get("instanceId")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                        }
                        (
                            200,
                            json!({
                                "enrollmentId": "enr_1",
                                "verificationUrl": format!("{base}/connections/enroll?id=enr_1"),
                                "expiresAt": "2999-01-01T00:00:00.000Z"
                            })
                            .to_string(),
                        )
                    } else if first.contains("/v1/connector/enrollment-claims") {
                        (
                            200,
                            json!({
                                "id": shared.instance_id.lock().unwrap().clone(),
                                "environment": "test",
                                "origins": [shared.origin.lock().unwrap().clone()]
                            })
                            .to_string(),
                        )
                    } else if first.contains("/v1/connector/instance-status") {
                        (200, json!({"status": "active", "active": true}).to_string())
                    } else if first.contains("/v1/connector/claims") {
                        *shared.last_claim_body.lock().unwrap() = text.clone();
                        let split = text.find("\r\n\r\n").unwrap_or(text.len());
                        let req_json: Value =
                            serde_json::from_str(&text[split + 4..]).unwrap_or(Value::Null);
                        let jws = req_json
                            .get("request")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let payload_part = jws.split('.').nth(1).unwrap_or_default();
                        let claims: Value = b64url_decode(payload_part)
                            .ok()
                            .and_then(|b| serde_json::from_slice(&b).ok())
                            .unwrap_or(Value::Null);
                        let claim_sub = claims
                            .get("sub")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let claim_cid = claims
                            .get("cid")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let claim_iss = claims
                            .get("iss")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let seal_pub = shared.seal_pub.lock().unwrap().clone();
                        let mut recipient = [0u8; 32];
                        if let Ok(bytes) = b64url_decode(&seal_pub) {
                            recipient.copy_from_slice(&bytes[..32.min(bytes.len())]);
                        }
                        let (eph_seed, _) =
                            crate::cloud_crypto::generate_raw_keypair("x25519").expect("eph");
                        let plaintext = json!({
                            "v": 1,
                            "accessToken": "tok-cloud",
                            "refreshToken": "ref-cloud",
                            "tokenType": "Bearer",
                            "accessTokenExpiresAt": "2999-01-01T00:00:00.000Z",
                            "refreshTokenExpiresAt": null,
                            "scopes": ["https://www.googleapis.com/auth/gmail.readonly"],
                            "subject": claim_sub,
                            "companyId": claim_cid,
                            "instanceId": claim_iss,
                            "environment": "test",
                            "provider": "google",
                            "profile": "gmail.read"
                        })
                        .to_string();
                        match crate::cloud_crypto::seal_envelope(
                            plaintext.as_bytes(),
                            &recipient,
                            &eph_seed,
                            "initial",
                            &claim_iss,
                            "test",
                            "google",
                            "gmail.read",
                            &["https://www.googleapis.com/auth/gmail.readonly".to_string()],
                            &[9u8; 12],
                        ) {
                            Ok(env) => (200, json!({"sealed": env}).to_string()),
                            Err(_) => (500, "{}".to_string()),
                        }
                    } else if first.contains("/v1/connect/token/") {
                        let exp = (now_unix() + 3600) * 1000;
                        (
                            200,
                            json!({
                                "token": "vtok-1",
                                "tokenId": "stk_1",
                                "expiresAt": exp,
                                "connector": {"id": "cid", "uid": "cuid", "type": "x"},
                                "tenantId": "ten_1"
                            })
                            .to_string(),
                        )
                    } else if first.contains("/mcp") {
                        if text.contains("server/discover") {
                            (
                                    200,
                                    json!({"jsonrpc": "2.0", "id": 1, "result": {"supportedVersions": ["2026-07-28"]}})
                                        .to_string(),
                                )
                        } else if text.contains("tools/list") {
                            (
                                    200,
                                    json!({"jsonrpc": "2.0", "id": 2, "result": {"tools": [
                                        {"name": "list_messages", "description": "List", "inputSchema": {"type": "object"}}
                                    ]}})
                                    .to_string(),
                                )
                        } else {
                            (
                                    200,
                                    json!({"jsonrpc": "2.0", "id": 3, "result": {"protocolVersion": "2026-07-28", "capabilities": {}, "serverInfo": {"name": "stub", "version": "1"}}})
                                        .to_string(),
                                )
                        }
                    } else {
                        (404, "{}".to_string())
                    };
                    let response = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                });
            }
        });
        port
    }

    async fn seed_connection(
        state: &AppState,
        cid: Uuid,
        creator: Option<Uuid>,
        policy: &str,
        status: &str,
        config: Value,
    ) -> (Uuid, Uuid) {
        let app = state
            .store
            .create_tool_application(
                cid,
                &NewToolApplicationFull {
                    application_key: Some(format!("app-w312-{}", Uuid::now_v7())),
                    name: format!("App {}", Uuid::now_v7()),
                    type_: "mcp_http".to_owned(),
                    status: "draft".to_owned(),
                    description: None,
                    plugin_id: None,
                    owner_agent_id: None,
                    owner_user_id: None,
                    metadata: "{}".to_owned(),
                },
            )
            .await
            .expect("app");
        let conn_id = Uuid::now_v7();
        let config_s = config.to_string();
        state
            .store
            .create_tool_connection(
                cid,
                &NewToolConnection {
                    id: conn_id,
                    application_id: app.id,
                    application_to_create: None,
                    name: format!("Conn {}", Uuid::now_v7()),
                    uid: format!("conn-w312-{}", Uuid::now_v7()),
                    connection_kind: "managed".to_string(),
                    connection_purpose: "tool".to_string(),
                    ownership: "customer".to_string(),
                    transport: "mcp_remote".to_string(),
                    auth_kind: "oauth".to_string(),
                    credential_policy: policy.to_string(),
                    status: status.to_string(),
                    enabled: status == "active",
                    agent_instructions: None,
                    config: config_s.clone(),
                    transport_config: config_s,
                    credential_refs: "[]".to_string(),
                    credential_secret_refs: "[]".to_string(),
                    created_by_agent_id: None,
                    created_by_user_id: creator.map(|u| u.to_string()),
                },
            )
            .await
            .expect("conn");
        (app.id, conn_id)
    }

    async fn seed_state(
        state: &AppState,
        cid: Uuid,
        conn: Uuid,
        owner: Uuid,
        code_verifier: &str,
        subject_user: Option<&str>,
    ) -> String {
        let raw = format!("state-{}", Uuid::now_v7());
        state
            .store
            .insert_tool_oauth_state(&NewToolOauthState {
                state_hash: sha256_hex(&raw),
                company_id: cid,
                connection_id: conn,
                code_verifier_enc: code_verifier.to_string(),
                client_id: "client-x".to_string(),
                redirect_uri: "http://127.0.0.1:3100/cb".to_string(),
                credential_policy: "shared".to_string(),
                created_by_user_id: owner.to_string(),
                session_id: "connect:x".to_string(),
                subject_user_id: subject_user.map(str::to_owned),
                subject_agent_id: None,
                return_to: None,
                issue_id: None,
                interaction_id: None,
                requested_scopes: None,
                expires_at: "2999-01-01T00:00:00.000Z".to_string(),
                created_at: rfc3339_now(),
            })
            .await
            .expect("state");
        raw
    }

    fn host_headers(port: u16) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            axum::http::header::HOST,
            axum::http::header::HeaderValue::from_str(&format!("127.0.0.1:{port}")).expect("host"),
        );
        h
    }

    #[tokio::test]
    async fn enrollment_lifecycle_and_cloud_callback() {
        let shared = std::sync::Arc::new(StubShared::default());
        let port = spawn_stub(shared.clone());
        let base = format!("http://127.0.0.1:{port}");
        // SAFETY: env mutation is test-only and restored at the end.
        unsafe {
            std::env::set_var("PAPERCLIP_CLOUD_CONNECTOR_BASE_URL", &base);
            std::env::set_var("PAPERCLIP_CLOUD_CONNECTOR_ENVIRONMENT", "test");
        }
        let app_state = local_state().await;
        let cid = seed_company(&app_state, "w312a").await;
        let owner = member_with_role(&app_state, cid, "owner", "OwnerW312").await;
        let admin = admin_board(owner, vec![cid]);

        // POST start → 201 pending with verificationUrl.
        let (status, body) = respond(enrollment_start_route(
            State(app_state.clone()),
            host_headers(port),
            admin.clone(),
            Json(json!({"companyId": cid.to_string()})),
        ))
        .await;
        assert_eq!(status, StatusCode::CREATED, "body: {body}");
        assert_eq!(body.get("status"), Some(&json!("pending")));
        assert!(
            body.get("verificationUrl")
                .and_then(Value::as_str)
                .unwrap()
                .contains("/connections/enroll?id=")
        );

        // Read pending returnState from the identity file.
        let identity_path = identity_path(&app_state);
        let identity_json: Value =
            serde_json::from_str(&std::fs::read_to_string(&identity_path).expect("identity file"))
                .expect("identity json");
        let pending_state = identity_json
            .pointer("/pending/returnState")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();

        // GET callback with wrong state → 400.
        let (status, _) = respond(enrollment_callback_route(
            State(app_state.clone()),
            Query(EnrollmentCallbackQuery {
                enrollment_id: Some("enr_1".to_string()),
                approval_code: Some("code-1".to_string()),
                state: Some("wrong".to_string()),
            }),
            admin.clone(),
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // GET callback correct → 303 enrolled + identity active.
        let (status, _) = respond(enrollment_callback_route(
            State(app_state.clone()),
            Query(EnrollmentCallbackQuery {
                enrollment_id: Some("enr_1".to_string()),
                approval_code: Some("code-1".to_string()),
                state: Some(pending_state),
            }),
            admin.clone(),
        ))
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&identity_path).expect("identity file"))
                .expect("identity json");
        assert_eq!(after.get("status").and_then(Value::as_str), Some("active"));

        // Cloud callback against the stub broker (sealed claim).
        let owner_actor = owner_board(owner, vec![cid]);
        let (_app, conn) = seed_connection(
            &app_state,
            cid,
            Some(owner),
            "shared",
            "draft",
            json!({
                "url": format!("{base}/mcp"),
                "sourceTemplateKey": "gmail",
                "connectionMethodKey": "paperclip-read"
            }),
        )
        .await;
        // Patch the stub's companyId expectation: our plaintext uses ""
        // companyId, so the callback binding check would fail; instead
        // assert the declined + missing-claimid paths here, and the full
        // happy claim in `cloud_claim_happy_path`.
        let raw_state = seed_state(
            &app_state,
            cid,
            conn,
            owner,
            "paperclip-cloud-connector",
            Some(&owner.to_string()),
        )
        .await;
        let (status, body) = respond(cloud_callback_inner(
            &app_state,
            &HeaderMap::new(),
            &CloudCallbackQuery {
                state: Some(raw_state.clone()),
                claim_id: None,
                error: None,
            },
            &owner_actor,
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert!(body.to_string().contains("missing a claim identifier"));
        // State NOT consumed by missing-claimid failure.
        assert!(
            peek_state(&app_state, &raw_state)
                .await
                .expect("peek")
                .is_some()
        );

        let (status, body) = respond(cloud_callback_inner(
            &app_state,
            &HeaderMap::new(),
            &CloudCallbackQuery {
                state: Some(raw_state.clone()),
                claim_id: None,
                error: Some("access_denied".to_string()),
            },
            &owner_actor,
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert!(body.to_string().contains("authorization did not complete"));
        assert!(
            peek_state(&app_state, &raw_state)
                .await
                .expect("peek")
                .is_none()
        );

        let owner_actor = owner_board(owner, vec![cid]);
        let (_app, conn) = seed_connection(
            &app_state,
            cid,
            Some(owner),
            "shared",
            "draft",
            json!({
                "url": format!("{base}/mcp"),
                "sourceTemplateKey": "gmail",
                "connectionMethodKey": "paperclip-read"
            }),
        )
        .await;
        let raw_state = seed_state(
            &app_state,
            cid,
            conn,
            owner,
            "paperclip-cloud-connector",
            Some(&owner.to_string()),
        )
        .await;
        let (status, body) = respond(cloud_callback_inner(
            &app_state,
            &HeaderMap::new(),
            &CloudCallbackQuery {
                state: Some(raw_state.clone()),
                claim_id: Some("cl_1".to_string()),
                error: None,
            },
            &owner_actor,
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        // Draft stays draft+disabled (critic correction).
        assert_eq!(
            body.pointer("/connection/status").and_then(Value::as_str),
            Some("draft")
        );
        assert_eq!(
            body.pointer("/connection/enabled").and_then(Value::as_bool),
            Some(false)
        );
        assert!(
            !body.to_string().contains("tok-cloud"),
            "token leaked: {body}"
        );
        // Grant carries vault refs; state consumed.
        let grants = app_state
            .store
            .list_tool_connection_grants(cid, conn)
            .await
            .expect("grants");
        assert_eq!(grants.len(), 1);
        assert!(
            grants[0]
                .credential_secret_refs
                .contains("oauth.access_token")
        );
        assert!(
            grants[0]
                .credential_secret_refs
                .contains("oauth.refresh_token")
        );
        assert!(
            grants[0]
                .provider_tenant
                .contains("paperclip_cloud_connector")
        );
        assert!(
            peek_state(&app_state, &raw_state)
                .await
                .expect("peek")
                .is_none()
        );

        // SAFETY: restore env.
        unsafe {
            std::env::remove_var("PAPERCLIP_CLOUD_CONNECTOR_BASE_URL");
            std::env::remove_var("PAPERCLIP_CLOUD_CONNECTOR_ENVIRONMENT");
        }
    }

    #[tokio::test]
    async fn vercel_callback_flow() {
        let shared = std::sync::Arc::new(StubShared::default());
        let port = spawn_stub(shared.clone());
        let base = format!("http://127.0.0.1:{port}");
        // SAFETY: env mutation is test-only and restored at the end.
        unsafe {
            std::env::set_var("PAPERCLIP_VERCEL_CONNECT_BASE_URL", &base);
            std::env::set_var("VERCEL_OIDC_TOKEN", "oidc-test-token");
        }
        let app_state = local_state().await;
        let cid = seed_company(&app_state, "w312c").await;
        let owner = member_with_role(&app_state, cid, "owner", "OwnerW312C").await;
        let owner_actor = owner_board(owner, vec![cid]);
        let (_app, conn) = seed_connection(
            &app_state,
            cid,
            Some(owner),
            "shared",
            "draft",
            json!({
                "url": format!("{base}/mcp"),
                "sourceTemplateKey": "vercel",
                "connectionMethodKey": "vercel-connect"
            }),
        )
        .await;
        app_state
            .store
            .set_tool_connection_credential(
                cid,
                conn,
                "vercel_connect",
                Some(
                    &json!({
                        "provider": "vercel_connect",
                        "connectorId": "cid",
                        "connectorUid": "cuid",
                        "service": "svc",
                        "connectorType": "x",
                        "principalMode": "user",
                        "headerName": "Authorization",
                        "headerPrefix": "Bearer ",
                        "scopes": ["read"]
                    })
                    .to_string(),
                ),
                &rfc3339_now(),
            )
            .await
            .expect("set credential");
        let raw_state = seed_state(
            &app_state,
            cid,
            conn,
            owner,
            "vercel-connect",
            Some(&owner.to_string()),
        )
        .await;
        let (status, body) = respond(vercel_callback_inner(
            &app_state,
            &HeaderMap::new(),
            &VercelCallbackQuery {
                state: Some(raw_state.clone()),
                error: None,
            },
            &owner_actor,
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(
            body.pointer("/connection/status").and_then(Value::as_str),
            Some("active")
        );
        let conn_json = body.get("connection").cloned().unwrap_or(Value::Null);
        let ext = conn_json
            .get("externalCredential")
            .cloned()
            .unwrap_or(Value::Null);
        assert_eq!(ext.get("tokenId").and_then(Value::as_str), Some("stk_1"));
        assert!(ext.get("subjectId").is_none(), "subjectId leaked: {ext}");
        assert!(
            !body.to_string().contains("vtok-1"),
            "bearer leaked: {body}"
        );

        // Replay → 400 (state burned).
        let (status, _) = respond(vercel_callback_inner(
            &app_state,
            &HeaderMap::new(),
            &VercelCallbackQuery {
                state: Some(raw_state),
                error: None,
            },
            &owner_actor,
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // SAFETY: restore env.
        unsafe {
            std::env::remove_var("PAPERCLIP_VERCEL_CONNECT_BASE_URL");
            std::env::remove_var("VERCEL_OIDC_TOKEN");
        }
    }

    fn sign_wake_assertion(
        seed: &[u8; 32],
        action: &str,
        request_id: &str,
        sub: &str,
        iat: i64,
        exp: i64,
    ) -> String {
        let header = json!({"alg": "EdDSA", "typ": CLOUD_CONTROL_JWS_TYPE, "kid": "k1"});
        let claims = json!({
            "v": 1,
            "iss": CLOUD_RUNTIME_ISSUER,
            "aud": CLOUD_CONTROL_AUDIENCE,
            "sub": sub,
            "action": action,
            "requestId": request_id,
            "iat": iat,
            "exp": exp,
        });
        let input = format!(
            "{}.{}",
            b64url_encode(serde_json::to_string(&header).unwrap().as_bytes()),
            b64url_encode(serde_json::to_string(&claims).unwrap().as_bytes())
        );
        let sig = crate::cloud_crypto::ed25519_sign(seed, input.as_bytes()).expect("sign");
        format!("{input}.{}", b64url_encode(&sig))
    }

    fn wake_headers(token: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(t) = token {
            h.insert(
                CLOUD_CONTROL_HEADER,
                axum::http::header::HeaderValue::from_str(t).expect("header"),
            );
        }
        h
    }

    #[tokio::test]
    async fn wake_flow_mirrors_ts_drain_test() {
        let (seed, public) = crate::cloud_crypto::generate_raw_keypair("ed25519").expect("keygen");
        let jwks = json!({"keys": [{
            "kty": "OKP", "crv": "Ed25519", "use": "sig", "alg": "EdDSA",
            "kid": "k1", "x": b64url_encode(&public)
        }]})
        .to_string();
        // SAFETY: env mutation is test-only and restored at the end.
        unsafe {
            std::env::set_var("PAPERCLIP_CLOUD_RUNTIME_IDENTITY_JWKS", &jwks);
            std::env::set_var("PAPERCLIP_CLOUD_STACK_ID", "stack-1");
        }
        reset_cloud_control_replay_fence_for_tests();
        let app_state = local_state().await;
        let now = now_unix();
        let fresh = |action: &str, rid: &str| {
            sign_wake_assertion(&seed, action, rid, "stack-1", now, now + 60)
        };
        let post = |token: Option<String>| {
            connector_events_wake_route(
                State(app_state.clone()),
                wake_headers(token.as_deref()),
                axum::http::Method::POST,
            )
        };

        // (1) no header -> 403
        let (status, _) = respond(post(None)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // (2) wrong action -> 401
        let (status, _) = respond(post(Some(fresh("lifecycle:read", "r-wrong-action")))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // rejected does not burn requestId: same id, correct action -> 503 (verified)
        let (status, _) = respond(post(Some(fresh(WAKE_ACTION, "r-wrong-action")))).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        // (3) correct action, no receiver -> 503 verbatim body
        let (status, body) = respond(post(Some(fresh(WAKE_ACTION, "r-1")))).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body.get("error").and_then(Value::as_str),
            Some("connection_event_receiver_unavailable")
        );
        // (4) register wake -> 202, count 1
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = count.clone();
        let unregister = register_connection_event_wake(std::sync::Arc::new(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        assert!(has_connection_event_wake_receiver());
        let token = fresh(WAKE_ACTION, "r-2");
        let (status, body) = respond(post(Some(token.clone()))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "body: {body}");
        assert_eq!(body.get("accepted"), Some(&json!(true)));
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
        // (5) replay -> 401, count still 1
        let (status, _) = respond(post(Some(token))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
        // (6) fresh token -> 202, count 2
        let (status, _) = respond(post(Some(fresh(WAKE_ACTION, "r-3")))).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 2);
        // wrong method with header -> 400; without -> 404
        let (status, _) = respond(connector_events_wake_route(
            State(app_state.clone()),
            wake_headers(Some(&fresh(WAKE_ACTION, "r-4"))),
            axum::http::Method::GET,
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = respond(connector_events_wake_route(
            State(app_state.clone()),
            HeaderMap::new(),
            axum::http::Method::GET,
        ))
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // (7) unregister -> 503 again
        unregister();
        assert!(!has_connection_event_wake_receiver());
        let (status, _) = respond(post(Some(fresh(WAKE_ACTION, "r-5")))).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 2);

        // Verifier branch checks (verbatim messages).
        let expired =
            sign_wake_assertion(&seed, WAKE_ACTION, "r-exp", "stack-1", now - 120, now - 60);
        assert_eq!(
            verify_cloud_control_assertion(&expired, WAKE_ACTION).unwrap_err(),
            "Cloud control assertion is expired or has an invalid lifetime"
        );
        let bad_stack = sign_wake_assertion(&seed, WAKE_ACTION, "r-stack", "other", now, now + 60);
        assert_eq!(
            verify_cloud_control_assertion(&bad_stack, WAKE_ACTION).unwrap_err(),
            "Cloud control assertion stack does not match this instance"
        );
        let long_lived =
            sign_wake_assertion(&seed, WAKE_ACTION, "r-long", "stack-1", now, now + 3600);
        assert_eq!(
            verify_cloud_control_assertion(&long_lived, WAKE_ACTION).unwrap_err(),
            "Cloud control assertion is expired or has an invalid lifetime"
        );

        // SAFETY: restore env.
        unsafe {
            std::env::remove_var("PAPERCLIP_CLOUD_RUNTIME_IDENTITY_JWKS");
            std::env::remove_var("PAPERCLIP_CLOUD_STACK_ID");
        }
        reset_cloud_control_replay_fence_for_tests();
    }

    #[test]
    fn profile_tables_sanity() {
        let (provider, scopes) = profile_definition("gmail.read").expect("gmail.read");
        assert_eq!(provider, "google");
        assert_eq!(
            scopes,
            vec!["https://www.googleapis.com/auth/gmail.readonly".to_string()]
        );
        let (provider, scopes) = profile_definition("workspace.all").expect("workspace.all");
        assert_eq!(provider, "google");
        assert_eq!(scopes.len(), 14);
        assert!(profile_definition("nope.nope").is_none());
    }
}
