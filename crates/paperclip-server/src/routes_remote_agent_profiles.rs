//! Remote agent profile routes (W4-04): `GET` and `POST`
//! `/api/companies/{cid}/remote-agent-profiles` over the
//! `remote_agent_profiles` table (migration 0074). A qualified
//! revision is immutable; the store serializes same-company
//! writes behind the company writer lock.
//!
//! The gate is the 404-fenced personal-preference composition:
//! signed-out callers get 401, bad/inaccessible companies 404
//! `resource not found`, then board admission. POST additionally
//! runs the viewer write check. Input validation is strict and
//! answers 422 without echoing arbitrary field names.

use axum::Json;
use axum::extract::{Path, RawQuery, State, rejection::JsonRejection};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::{PutRemoteAgentProfile, StoreError};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

const SERVICE: &str = "aws_bedrock_agentcore_harness";
const REQUIRED_CONFIG_FIELDS: [&str; 15] = [
    "region",
    "accountId",
    "harnessArn",
    "harnessVersion",
    "endpointArn",
    "endpointQualifier",
    "agentRuntimeArn",
    "memoryArn",
    "memoryId",
    "invocationRoleArn",
    "contextBucket",
    "contextPrefix",
    "contextKmsKeyArn",
    "qualificationRevision",
    "defaultModel",
];

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route(
        "/api/companies/{cid}/remote-agent-profiles",
        get(list_profiles).post(save_profile),
    )
}

type HandlerResult = Result<Response, ApiError>;

fn validation(message: &str) -> ApiError {
    ApiError::validation(message)
}

/// Company fence first (404 for bad, missing or inaccessible
/// companies), then board admission; writes also run the viewer
/// read-only check.
pub(crate) async fn gate(
    state: &AppState,
    actor: &Actor,
    cid: &str,
    write: bool,
) -> Result<Uuid, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let company_id = Uuid::parse_str(cid).map_err(|_| ApiError::resource_not_found())?;
    if !actor.can_access_company(company_id) {
        return Err(ApiError::resource_not_found());
    }
    state
        .store
        .get_company(company_id)
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => ApiError::resource_not_found(),
            other => ApiError::from(other),
        })?;
    actor.require_board()?;
    if write {
        actor.require_company(company_id)?;
    }
    Ok(company_id)
}

async fn list_profiles(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    RawQuery(query): RawQuery,
) -> HandlerResult {
    let company_id = gate(&state, &actor, &cid, false).await?;
    check_service_query(query.as_deref())?;
    let profiles = state
        .store
        .list_remote_agent_profiles(company_id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(Value::Array(profiles)).into_response())
}

/// GET permits a single `service` parameter carrying the one
/// supported literal; incorrect or repeated values answer 422.
/// Other query fields are ignored.
fn check_service_query(query: Option<&str>) -> Result<(), ApiError> {
    let Some(query) = query else {
        return Ok(());
    };
    let mut seen: Option<&str> = None;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == "service" {
            if seen.is_some() {
                return Err(validation("Unsupported remote agent service"));
            }
            seen = Some(value);
        }
    }
    match seen {
        None => Ok(()),
        Some(SERVICE) => Ok(()),
        Some(_) => Err(validation("Unsupported remote agent service")),
    }
}

async fn save_profile(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> HandlerResult {
    let company_id = gate(&state, &actor, &cid, true).await?;
    let mut input = parse_input(body)?;
    input.revision = qualification_revision(&input)?;
    let actor_id = crate::routes_issues::board_user_id(&actor);
    let saved = state
        .store
        .put_remote_agent_profile(company_id, &actor_id, &input)
        .await
        .map_err(ApiError::from)?;
    Ok((StatusCode::CREATED, Json(saved)).into_response())
}

// -- credential shape ----------------------------------------------------------

/// True when the text carries credential-shaped material: the
/// redactor would change it, or it matches a known secret-token
/// shape. The fixed public model literal is exempt.
pub(crate) fn has_credential_shape(value: &str) -> bool {
    if value == "global.anthropic.claude-sonnet-4-6" {
        return false;
    }
    if paperclip_domain::redaction::redact_text(value) != value {
        return true;
    }
    let trimmed = value.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    for word in ["basic", "bearer"] {
        if let Some(rest) = lower.strip_prefix(word)
            && rest.starts_with(|c: char| c.is_whitespace())
            && rest.trim_start().chars().next().is_some()
        {
            return true;
        }
    }
    if run_after(value, "sk-", 8, |c| {
        c.is_ascii_alphanumeric() || c == '_' || c == '-'
    }) {
        return true;
    }
    let long = [
        "gho_",
        "ghp_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "sk_live_",
        "sk_test_",
        "rk_live_",
        "glpat-",
        "AIza",
    ];
    for prefix in long {
        if run_after(value, prefix, 12, |c| {
            c.is_ascii_alphanumeric() || c == '_' || c == '-'
        }) {
            return true;
        }
    }
    for prefix in ["xoxb-", "xoxa-", "xoxp-", "xoxr-", "xoxs-"] {
        if value.match_indices(prefix).any(|(idx, _)| {
            value[idx + prefix.len()..]
                .chars()
                .next()
                .is_some_and(|c| !c.is_whitespace())
        }) {
            return true;
        }
    }
    if run_after(value, "AKIA", 16, |c| {
        c.is_ascii_uppercase() || c.is_ascii_digit()
    }) {
        return true;
    }
    value.contains("-----BEGIN") && value.contains("PRIVATE KEY-----")
}

/// True when a word begins with `prefix` and at least `min` characters
/// matching `accept`. Within a word it is no key: "task-management".
fn run_after(value: &str, prefix: &str, min: usize, accept: impl Fn(char) -> bool) -> bool {
    value.match_indices(prefix).any(|(idx, _)| {
        let before = value[..idx].chars().next_back();
        !before.is_some_and(char::is_alphanumeric)
            && value[idx + prefix.len()..]
                .chars()
                .take_while(|c| accept(*c))
                .count()
                >= min
    })
}

// -- input validation ----------------------------------------------------------

pub(crate) fn name_field(
    object: &Map<String, Value>,
    key: &str,
    label: &str,
) -> Result<String, ApiError> {
    let Some(Value::String(text)) = object.get(key) else {
        return Err(validation(label));
    };
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > 200
        || trimmed.chars().any(|c| c.is_control())
    {
        return Err(validation(label));
    }
    Ok(trimmed.to_owned())
}

fn parse_configuration(value: Option<&Value>) -> Result<Value, ApiError> {
    let Some(Value::Object(config)) = value else {
        return Err(validation("Remote Agent configuration must be an object"));
    };
    for field in REQUIRED_CONFIG_FIELDS {
        let valid = matches!(config.get(field), Some(Value::String(text))
            if !text.trim().is_empty()
                && text.chars().count() <= 2048
                && !text.chars().any(|c| c.is_control()));
        if !valid {
            return Err(validation(&format!("configuration.{field} is required")));
        }
    }
    for key in config.keys() {
        if !REQUIRED_CONFIG_FIELDS.contains(&key.as_str())
            && key != "eventExpiryDays"
            && key != "defaultMaxEstimatedSessionCostUsd"
        {
            return Err(validation("Unsupported configuration field"));
        }
    }
    for field in REQUIRED_CONFIG_FIELDS {
        if let Some(Value::String(text)) = config.get(field)
            && has_credential_shape(text)
        {
            return Err(validation(
                "Remote Agent configuration must not contain credential-shaped keys or values",
            ));
        }
    }
    Ok(value.expect("object checked").clone())
}

/// Parse and validate the POST body in the pinned field order.
/// Semantic failures answer 422 (`ApiError::validation`).
fn parse_input(
    body: Result<Json<Value>, JsonRejection>,
) -> Result<PutRemoteAgentProfile, ApiError> {
    let Ok(Json(value)) = body else {
        return Err(validation("Remote Agent profile body is required"));
    };
    let Some(object) = value.as_object() else {
        return Err(validation("Remote Agent profile body is required"));
    };
    if object.contains_key("credentialSecretId") {
        return Err(validation(
            "AWS AgentCore profiles use workload identity, not a credential secret",
        ));
    }
    if object.get("service").and_then(Value::as_str) != Some(SERVICE) {
        return Err(validation("Unsupported remote agent service"));
    }
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "service"
                | "profileKey"
                | "displayName"
                | "configuration"
                | "enabled"
                | "retentionAcknowledged"
                | "qualification"
        ) {
            return Err(validation("Unsupported Remote Agent profile field"));
        }
    }
    let flag = |name: &str| -> Result<bool, ApiError> {
        match object.get(name) {
            None => Ok(false),
            Some(Value::Bool(value)) => Ok(*value),
            Some(_) => Err(validation(
                "enabled and retentionAcknowledged must be booleans",
            )),
        }
    };
    let enabled = flag("enabled")?;
    let retention_acknowledged = flag("retentionAcknowledged")?;

    let profile_key = name_field(object, "profileKey", "Profile key is required")?;
    let display_name = name_field(object, "displayName", "Display name is required")?;
    if Uuid::parse_str(&profile_key).is_ok() {
        return Err(validation("Profile key must not be UUID-shaped"));
    }
    if has_credential_shape(&profile_key) || has_credential_shape(&display_name) {
        return Err(validation(
            "Remote Agent profile must not contain credential-shaped keys or values",
        ));
    }

    let configuration = parse_configuration(object.get("configuration"))?;
    let config = configuration.as_object().expect("validated object");
    let expiry_ok = matches!(config.get("eventExpiryDays"), Some(Value::Number(number)) if number.as_f64() == Some(90.0));
    if !expiry_ok {
        return Err(validation(
            "AWS AgentCore profile requires a 90-day Memory expiry",
        ));
    }
    if config.get("qualificationRevision").and_then(Value::as_str)
        != Some("aws-agentcore-harness-context-v2")
    {
        return Err(validation(
            "AWS AgentCore profile requires the qualified harness revision",
        ));
    }
    if config.get("defaultModel").and_then(Value::as_str)
        != Some("global.anthropic.claude-sonnet-4-6")
    {
        return Err(validation(
            "Remote Agent model must be global.anthropic.claude-sonnet-4-6",
        ));
    }
    let spend_ok = matches!(
        config.get("defaultMaxEstimatedSessionCostUsd"),
        Some(Value::Number(number))
            if number.as_f64().is_some_and(|amount| amount.is_finite() && amount > 0.0)
    );
    if !spend_ok {
        return Err(validation(
            "AWS AgentCore default estimated spend ceiling must be positive",
        ));
    }

    if enabled && !retention_acknowledged {
        return Err(validation(
            "Enabling a remote agent requires retention acknowledgement",
        ));
    }
    let qualification = match object.get("qualification") {
        None => Value::Object(Map::new()),
        Some(Value::Object(map)) if map.is_empty() => Value::Object(Map::new()),
        Some(Value::Object(map)) => {
            if map.len() != 1 || !map.contains_key("suite") {
                return Err(validation(
                    "AWS AgentCore qualification must contain the exact qualification attestation fields",
                ));
            }
            let suite = map.get("suite").and_then(Value::as_str);
            if let Some(suite) = suite
                && has_credential_shape(suite)
            {
                return Err(validation(
                    "Remote Agent qualification must not contain credential-shaped keys or values",
                ));
            }
            if suite != Some("aws-agentcore-harness-context-v2") {
                return Err(validation(
                    "AWS AgentCore qualification attestation does not match the qualified harness suite",
                ));
            }
            Value::Object(map.clone())
        }
        Some(_) => {
            return Err(validation("AWS AgentCore qualification must be an object"));
        }
    };
    if enabled && qualification.as_object().is_some_and(|map| map.is_empty()) {
        return Err(validation(
            "AWS AgentCore qualification attestation is required before enablement",
        ));
    }

    Ok(PutRemoteAgentProfile {
        profile_key,
        display_name,
        configuration,
        enabled,
        retention_acknowledged,
        qualification,
        revision: None,
    })
}

/// Digest of the immutable qualification inputs: the profile
/// service, the configuration minus the mutable model and spend
/// fields (with the expiry normalized to integer 90), the
/// retention flag and the attestation. Keys sort lexically at
/// every level. Empty qualification means unattested (`None`).
fn qualification_revision(input: &PutRemoteAgentProfile) -> Result<Option<String>, ApiError> {
    if input
        .qualification
        .as_object()
        .is_some_and(|map| map.is_empty())
    {
        return Ok(None);
    }
    let Some(mut config) = input.configuration.as_object().cloned() else {
        return Ok(None);
    };
    config.remove("defaultModel");
    config.remove("defaultMaxEstimatedSessionCostUsd");
    config.insert("eventExpiryDays".to_owned(), json!(90));
    let payload = json!({
        "service": SERVICE,
        "configuration": Value::Object(config),
        "retentionAcknowledged": input.retention_acknowledged,
        "qualification": input.qualification,
    });
    let text = serde_json::to_string(&sort_value(&payload))
        .map_err(|_| ApiError::internal("internal error"))?;
    Ok(Some(format!("sha256:{}", crate::auth::sha256_hex(&text))))
}

pub(crate) fn sort_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut sorted = Map::new();
            for key in keys {
                sorted.insert(key.clone(), sort_value(&map[key]));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_value).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_core;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-remote-profiles-route-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn local_router() -> (Router, AppState) {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let state = AppState::new(store, local_config());
        let router = Router::new()
            .merge(routes_core::routes())
            .merge(routes())
            .with_state(state.clone());
        (router, state)
    }

    fn board_request(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(1)));
        req
    }

    fn agent_request(method: Method, uri: &str, key: &str, body: Option<Value>) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request")
    }

    fn anonymous_request(method: Method, uri: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request")
    }

    async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn create_company(router: &Router, prefix: &str) -> Uuid {
        let (status, company) = send(
            router.clone(),
            board_request(
                Method::POST,
                "/api/companies",
                Some(json!({ "name": format!("{prefix}Co"), "issuePrefix": prefix })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{company}");
        Uuid::parse_str(company["id"].as_str().expect("company id")).expect("uuid")
    }

    async fn agent_key(router: &Router, cid: Uuid) -> String {
        let (status, agent) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/companies/{cid}/agents"),
                Some(json!({ "name": "Worker" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{agent}");
        let agent_id = agent["id"].as_str().expect("agent id");
        let (status, key_body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/agents/{agent_id}/keys"),
                Some(json!({ "name": "k1", "responsibleUserId": "user-1" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{key_body}");
        key_body["key"].as_str().expect("plaintext key").to_owned()
    }

    fn uri(cid: Uuid) -> String {
        format!("/api/companies/{cid}/remote-agent-profiles")
    }

    fn valid_body() -> Value {
        json!({
            "service": "aws_bedrock_agentcore_harness",
            "profileKey": "primary",
            "displayName": "Primary",
            "configuration": {
                "region": "us-east-1",
                "accountId": "123456789012",
                "harnessArn": "arn:aws:bedrock-agentcore:us-east-1:123456789012:harness/example",
                "harnessVersion": "1",
                "endpointArn": "arn:aws:bedrock-agentcore:us-east-1:123456789012:endpoint/example",
                "endpointQualifier": "DEFAULT",
                "agentRuntimeArn": "arn:aws:bedrock-agentcore:us-east-1:123456789012:runtime/example",
                "memoryArn": "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/example",
                "memoryId": "memory-123",
                "invocationRoleArn": "arn:aws:iam::123456789012:role/example",
                "contextBucket": "example-bucket",
                "contextPrefix": "context/",
                "contextKmsKeyArn": "arn:aws:kms:us-east-1:123456789012:key/example",
                "qualificationRevision": "aws-agentcore-harness-context-v2",
                "defaultModel": "global.anthropic.claude-sonnet-4-6",
                "eventExpiryDays": 90,
                "defaultMaxEstimatedSessionCostUsd": 1
            },
            "qualification": { "suite": "aws-agentcore-harness-context-v2" }
        })
    }

    async fn post_profile(router: &Router, cid: Uuid, body: Value) -> (StatusCode, Value) {
        send(
            router.clone(),
            board_request(Method::POST, &uri(cid), Some(body)),
        )
        .await
    }

    async fn get_list(router: &Router, cid: Uuid) -> (StatusCode, Value) {
        send(router.clone(), board_request(Method::GET, &uri(cid), None)).await
    }

    async fn profile_count(state: &AppState) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM remote_agent_profiles")
            .fetch_one(state.store.pool())
            .await
            .expect("profile count")
    }

    async fn activity_count(state: &AppState) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log WHERE action = 'remote_agent_profile.upserted'",
        )
        .fetch_one(state.store.pool())
        .await
        .expect("activity count")
    }

    fn session_board(user_id: Uuid, memberships: Vec<Uuid>) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships,
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        }
    }

    fn viewer_board(user_id: Uuid, cid: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![cid],
            read_only_companies: vec![cid],
            read_only: true,
            restricted_key: false,
        }
    }

    async fn body_of(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn call_list(
        state: &AppState,
        actor: Actor,
        cid: Uuid,
        query: Option<String>,
    ) -> (StatusCode, Value) {
        match list_profiles(
            State(state.clone()),
            actor,
            Path(cid.to_string()),
            RawQuery(query),
        )
        .await
        {
            Ok(response) => body_of(response).await,
            Err(err) => body_of(err.into_response()).await,
        }
    }

    async fn call_post(
        state: &AppState,
        actor: Actor,
        cid: Uuid,
        body: Value,
    ) -> (StatusCode, Value) {
        match save_profile(
            State(state.clone()),
            actor,
            Path(cid.to_string()),
            Ok(Json(body)),
        )
        .await
        {
            Ok(response) => body_of(response).await,
            Err(err) => body_of(err.into_response()).await,
        }
    }

    #[tokio::test]
    async fn remote_profile_disabled_then_enabled() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "RPE").await;

        let (status, saved) = post_profile(&router, cid, valid_body()).await;
        assert_eq!(status, StatusCode::CREATED, "{saved}");
        assert_eq!(saved["qualifiedAt"], Value::Null);
        assert_eq!(saved["qualifiedRevision"], Value::Null);
        assert_eq!(saved["enabled"], false);
        let id = saved["id"].clone();
        let created_at = saved["createdAt"].clone();

        let mut enable = valid_body();
        enable["enabled"] = json!(true);
        enable["retentionAcknowledged"] = json!(true);
        let (status, saved) = post_profile(&router, cid, enable).await;
        assert_eq!(status, StatusCode::CREATED, "{saved}");
        assert_eq!(saved["id"], id);
        assert_eq!(saved["createdAt"], created_at);
        assert_eq!(saved["enabled"], true);
        assert!(saved["qualifiedAt"].as_str().is_some_and(|s| !s.is_empty()));
        let revision = saved["qualifiedRevision"]
            .as_str()
            .expect("revision")
            .to_owned();
        assert!(revision.starts_with("sha256:"), "{revision}");
        assert_eq!(saved["service"], "aws_bedrock_agentcore_harness");
    }

    #[tokio::test]
    async fn remote_profile_repeat_and_allowed_change() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "RPR").await;
        let mut enable = valid_body();
        enable["enabled"] = json!(true);
        enable["retentionAcknowledged"] = json!(true);
        let (status, saved) = post_profile(&router, cid, enable.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "{saved}");
        let qualified_at = saved["qualifiedAt"].clone();
        let revision = saved["qualifiedRevision"].clone();

        let mut again = enable.clone();
        again["displayName"] = json!("Renamed");
        again["configuration"]["defaultMaxEstimatedSessionCostUsd"] = json!(2);
        let (status, saved) = post_profile(&router, cid, again).await;
        assert_eq!(status, StatusCode::CREATED, "{saved}");
        assert_eq!(saved["qualifiedAt"], qualified_at);
        assert_eq!(saved["qualifiedRevision"], revision);
        assert_eq!(saved["displayName"], "Renamed");
        assert_eq!(profile_count(&state).await, 1);

        let mut early = valid_body();
        early["profileKey"] = json!("early");
        early["displayName"] = json!("Aardvark");
        let (status, _) = post_profile(&router, cid, early).await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, list) = get_list(&router, cid).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let names: Vec<&str> = list
            .as_array()
            .expect("array")
            .iter()
            .filter_map(|row| row["displayName"].as_str())
            .collect();
        assert_eq!(names, ["Aardvark", "Renamed"]);
    }

    #[tokio::test]
    async fn remote_profile_qualified_revision_is_immutable() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "RPI").await;
        let mut enable = valid_body();
        enable["enabled"] = json!(true);
        enable["retentionAcknowledged"] = json!(true);
        let (status, saved) = post_profile(&router, cid, enable.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "{saved}");

        let mut changed_role = enable.clone();
        changed_role["configuration"]["invocationRoleArn"] =
            json!("arn:aws:iam::123456789012:role/other");
        let (status, body) = post_profile(&router, cid, changed_role).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "Qualified Remote Agent configuration revision is immutable; create a new profile key"
        );

        let mut dropped = enable.clone();
        dropped["enabled"] = json!(false);
        dropped
            .as_object_mut()
            .expect("object")
            .remove("qualification");
        let (status, body) = post_profile(&router, cid, dropped).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        let (status, list) = get_list(&router, cid).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let rows = list.as_array().expect("array");
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0]["configuration"]["invocationRoleArn"],
            "arn:aws:iam::123456789012:role/example"
        );
    }

    #[tokio::test]
    async fn remote_profile_bad_metadata_is_refused() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "RPB").await;

        let cases: Vec<(Value, &str)> = {
            let mut credential_field = valid_body();
            credential_field["credentialSecretId"] = json!("secret-1");
            let mut unknown_config = valid_body();
            unknown_config["configuration"]["surprise"] = json!("x");
            let mut secret_name = valid_body();
            secret_name["displayName"] = json!("Bearer abcdefghij");
            let mut secret_value = valid_body();
            secret_value["configuration"]["region"] = json!("sk-12345678abcd");
            let mut wrong_suite = valid_body();
            wrong_suite["qualification"]["suite"] = json!("other-suite");
            let mut wrong_model = valid_body();
            wrong_model["configuration"]["defaultModel"] = json!("gpt-other");
            let mut wrong_expiry = valid_body();
            wrong_expiry["configuration"]["eventExpiryDays"] = json!(30);
            let mut missing_spend = valid_body();
            missing_spend["configuration"]
                .as_object_mut()
                .expect("config")
                .remove("defaultMaxEstimatedSessionCostUsd");
            let mut zero_spend = valid_body();
            zero_spend["configuration"]["defaultMaxEstimatedSessionCostUsd"] = json!(0);
            vec![
                (
                    credential_field,
                    "AWS AgentCore profiles use workload identity, not a credential secret",
                ),
                (unknown_config, "Unsupported configuration field"),
                (
                    secret_name,
                    "Remote Agent profile must not contain credential-shaped keys or values",
                ),
                (
                    secret_value,
                    "Remote Agent configuration must not contain credential-shaped keys or values",
                ),
                (
                    wrong_suite,
                    "AWS AgentCore qualification attestation does not match the qualified harness suite",
                ),
                (
                    wrong_model,
                    "Remote Agent model must be global.anthropic.claude-sonnet-4-6",
                ),
                (
                    wrong_expiry,
                    "AWS AgentCore profile requires a 90-day Memory expiry",
                ),
                (
                    missing_spend,
                    "AWS AgentCore default estimated spend ceiling must be positive",
                ),
                (
                    zero_spend,
                    "AWS AgentCore default estimated spend ceiling must be positive",
                ),
            ]
        };
        for (body, expected) in cases {
            let (status, resp) = post_profile(&router, cid, body).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
            assert_eq!(resp["error"], expected, "{resp}");
        }
        assert_eq!(profile_count(&state).await, 0);
        assert_eq!(activity_count(&state).await, 0);
    }

    #[tokio::test]
    async fn remote_profile_gate_and_viewer() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "RPG").await;
        let other_cid = create_company(&router, "RPO").await;
        let own_key = agent_key(&router, cid).await;
        let foreign_key = agent_key(&router, other_cid).await;

        let (status, body) = send(router.clone(), anonymous_request(Method::GET, &uri(cid))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "authentication required");

        let (status, body) = send(
            router.clone(),
            agent_request(Method::GET, &uri(cid), &own_key, None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "board access required");

        let (status, body) = send(
            router.clone(),
            agent_request(Method::GET, &uri(cid), &foreign_key, None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "resource not found");

        let member_id = Uuid::new_v4();
        let (status, saved) = call_post(
            &state,
            session_board(member_id, vec![cid]),
            cid,
            valid_body(),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{saved}");

        let (status, member_list) =
            call_list(&state, session_board(member_id, vec![cid]), cid, None).await;
        assert_eq!(status, StatusCode::OK, "{member_list}");
        let (status, viewer_list) =
            call_list(&state, viewer_board(Uuid::new_v4(), cid), cid, None).await;
        assert_eq!(status, StatusCode::OK, "{viewer_list}");
        assert_eq!(viewer_list, member_list);

        let (status, body) =
            call_post(&state, viewer_board(Uuid::new_v4(), cid), cid, valid_body()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Viewer access is read-only");
        assert_eq!(profile_count(&state).await, 1);
    }

    #[tokio::test]
    async fn remote_profile_company_isolation() {
        let (router, state) = local_router().await;
        let cid_a = create_company(&router, "RIA").await;
        let cid_b = create_company(&router, "RIB").await;
        let (status, saved_a) = post_profile(&router, cid_a, valid_body()).await;
        assert_eq!(status, StatusCode::CREATED, "{saved_a}");
        let (status, saved_b) = post_profile(&router, cid_b, valid_body()).await;
        assert_eq!(status, StatusCode::CREATED, "{saved_b}");
        assert_ne!(saved_a["id"], saved_b["id"]);
        assert_eq!(profile_count(&state).await, 2);

        let (status, body) = call_list(
            &state,
            session_board(Uuid::new_v4(), vec![cid_a]),
            cid_b,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "resource not found");
    }

    #[tokio::test]
    async fn remote_profile_concurrent_first_qualification() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "RPC").await;
        let mut first = valid_body();
        first["enabled"] = json!(true);
        first["retentionAcknowledged"] = json!(true);
        first["configuration"]["invocationRoleArn"] = json!("arn:aws:iam::123456789012:role/first");
        let mut second = first.clone();
        second["configuration"]["invocationRoleArn"] =
            json!("arn:aws:iam::123456789012:role/second");

        let (a, b) = tokio::join!(
            post_profile(&router, cid, first),
            post_profile(&router, cid, second),
        );
        let mut statuses = [a.0, b.0];
        statuses.sort();
        assert!(statuses.contains(&StatusCode::CREATED), "{statuses:?}");
        assert!(statuses.contains(&StatusCode::CONFLICT), "{statuses:?}");
        assert_eq!(profile_count(&state).await, 1);
        let (status, list) = get_list(&router, cid).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let rows = list.as_array().expect("array");
        assert_eq!(rows.len(), 1);
        assert!(rows[0]["qualifiedRevision"].as_str().is_some());
    }
}
