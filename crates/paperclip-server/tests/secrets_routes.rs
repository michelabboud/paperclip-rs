//! Secrets route tests: board create/list/reveal/rotate/delete,
//! agent resolve-by-name, agent reveal 403, user-scope hidden from
//! agents. Provider unit tests live in `services::secrets`.

use std::net::{IpAddr, SocketAddr};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use paperclip_server::AppState;
use paperclip_server::config::Config;
use paperclip_server::{routes_core, routes_issues, routes_secrets};
use serde_json::Value;
use tower::ServiceExt;

fn loopback_peer() -> SocketAddr {
    SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
}

async fn router() -> axum::Router {
    router_with_strict(false).await
}

async fn router_with_strict(strict: bool) -> axum::Router {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let home = std::env::temp_dir().join(format!(
        "paperclip-secrets-route-test-{}",
        std::process::id()
    ));
    let config = Config::from_getter(|key| match key {
        "PAPERCLIP_SECRETS_MASTER_KEY" => Some("01234567890123456789012345678901".to_owned()),
        "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
        "PAPERCLIP_SECRETS_STRICT_MODE" => strict.then(|| "true".to_owned()),
        _ => None,
    })
    .expect("local_trusted config");
    let state = AppState::new(store, config);
    routes_core::routes()
        .merge(routes_issues::routes())
        .merge(routes_secrets::routes())
        .with_state(state)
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
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    req
}

fn agent_request(method: Method, uri: &str, key: &str, body: Option<Value>) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(match body {
            Some(value) => Body::from(value.to_string()),
            None => Body::empty(),
        })
        .expect("request")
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

/// Board-seeded company plus one active agent with a live API key.
async fn company_and_agent_key(router: &axum::Router, prefix: &str) -> (String, String) {
    let (status, company) = send(
        router.clone(),
        board_request(
            Method::POST,
            "/api/companies",
            Some(serde_json::json!({
                "name": format!("{prefix}Co"),
                "issuePrefix": prefix,
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{company}");
    let cid = company["id"].as_str().expect("company id").to_owned();

    let (status, agent) = send(
        router.clone(),
        board_request(
            Method::POST,
            &format!("/api/companies/{cid}/agents"),
            Some(serde_json::json!({ "name": "Worker" })),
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
            Some(serde_json::json!({ "name": "k1", "responsibleUserId": "user-1" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{key_body}");
    let raw_key = key_body["key"].as_str().expect("plaintext key").to_owned();
    (cid, raw_key)
}

#[tokio::test]
async fn board_lifecycle_agent_resolve_and_reveal_rules() {
    let router = router().await;
    let (cid, agent_key) = company_and_agent_key(&router, "SEC").await;
    let base = format!("/api/companies/{cid}/secrets");

    // Board creates; 201 with metadata only.
    let (status, created) = send(
        router.clone(),
        board_request(
            Method::POST,
            &base,
            Some(serde_json::json!({ "name": "OPENAI_API_KEY", "value": "sk-old-value" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["version"], 1);
    assert_eq!(created["scope"], "company");
    let id = created["id"].as_str().expect("secret id").to_owned();
    assert!(created.get("value").is_none());

    // Board list: full metadata, no value or ciphertext anywhere.
    let (status, list) = send(router.clone(), board_request(Method::GET, &base, None)).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let items = list.as_array().expect("list array");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], id);
    assert_eq!(items[0]["version"], 1);
    assert!(items[0].get("value").is_none());
    assert!(!list.to_string().contains("sk-old-value"));

    // Agent list (non-strict): name and scope only.
    let (status, agent_list) = send(
        router.clone(),
        agent_request(Method::GET, &base, &agent_key, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{agent_list}");
    let agent_items = agent_list.as_array().expect("agent list array");
    assert_eq!(agent_items.len(), 1);
    assert_eq!(agent_items[0]["name"], "OPENAI_API_KEY");
    assert_eq!(agent_items[0]["scope"], "company");
    assert!(agent_items[0].get("value").is_none());
    assert!(agent_items[0].get("id").is_none());

    // Agent resolves by name and receives the value.
    let (status, resolved) = send(
        router.clone(),
        agent_request(
            Method::POST,
            &format!("{base}/resolve"),
            &agent_key,
            Some(serde_json::json!({ "name": "OPENAI_API_KEY" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resolved}");
    assert_eq!(resolved["value"], "sk-old-value");
    assert_eq!(resolved["version"], 1);

    // Agent reveal is forbidden even in non-strict mode.
    let (status, denied) = send(
        router.clone(),
        agent_request(
            Method::GET,
            &format!("{base}/{id}?reveal=true"),
            &agent_key,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");

    // Board rotates via the rotate route (Phase 12 S3 flip:
    // PATCH is metadata-only now): version 2, resolve returns
    // the new value.
    let (status, rotated) = send(
        router.clone(),
        board_request(
            Method::POST,
            &format!("{base}/{id}/rotate"),
            Some(serde_json::json!({ "value": "sk-new-value" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    assert_eq!(rotated["version"], 2);
    assert!(rotated.get("value").is_none());

    let (status, resolved) = send(
        router.clone(),
        agent_request(
            Method::POST,
            &format!("{base}/resolve"),
            &agent_key,
            Some(serde_json::json!({ "name": "OPENAI_API_KEY" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resolved}");
    assert_eq!(resolved["value"], "sk-new-value");
    assert_eq!(resolved["version"], 2);

    // Board reveal returns the decrypted value.
    let (status, revealed) = send(
        router.clone(),
        board_request(Method::GET, &format!("{base}/{id}?reveal=true"), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{revealed}");
    assert_eq!(revealed["value"], "sk-new-value");

    // Delete: 204, then resolve is 404.
    let (status, _) = send(
        router.clone(),
        board_request(Method::DELETE, &format!("{base}/{id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = send(
        router.clone(),
        agent_request(
            Method::POST,
            &format!("{base}/resolve"),
            &agent_key,
            Some(serde_json::json!({ "name": "OPENAI_API_KEY" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn validation_duplicate_and_user_scope_hidden_from_agents() {
    let router = router().await;
    let (cid, agent_key) = company_and_agent_key(&router, "SCOPE").await;
    let base = format!("/api/companies/{cid}/secrets");

    // Bad name and empty value are validation errors.
    let (status, _) = send(
        router.clone(),
        board_request(
            Method::POST,
            &base,
            Some(serde_json::json!({ "name": "bad name!", "value": "x" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = send(
        router.clone(),
        board_request(
            Method::POST,
            &base,
            Some(serde_json::json!({ "name": "OK_NAME", "value": "" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Agents cannot create secrets.
    let (status, _) = send(
        router.clone(),
        agent_request(
            Method::POST,
            &base,
            &agent_key,
            Some(serde_json::json!({ "name": "AGENT_MADE", "value": "x" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // User-scope secret: board resolves it, agent gets 404.
    let (status, created) = send(
        router.clone(),
        board_request(
            Method::POST,
            &base,
            Some(serde_json::json!({
                "name": "USER_TOKEN",
                "value": "user-secret-value",
                "scope": "user",
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");

    // Duplicate (company, name, scope) conflicts.
    let (status, _) = send(
        router.clone(),
        board_request(
            Method::POST,
            &base,
            Some(serde_json::json!({
                "name": "USER_TOKEN",
                "value": "again",
                "scope": "user",
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, _) = send(
        router.clone(),
        agent_request(
            Method::POST,
            &format!("{base}/resolve"),
            &agent_key,
            Some(serde_json::json!({ "name": "USER_TOKEN", "scope": "user" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, resolved) = send(
        router.clone(),
        board_request(
            Method::POST,
            &format!("{base}/resolve"),
            Some(serde_json::json!({ "name": "USER_TOKEN", "scope": "user" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resolved}");
    assert_eq!(resolved["value"], "user-secret-value");
    assert_eq!(resolved["scope"], "user");
}

#[tokio::test]
async fn strict_mode_agent_resolve_and_get_are_forbidden() {
    let router = router_with_strict(true).await;
    let (cid, agent_key) = company_and_agent_key(&router, "STR").await;
    let base = format!("/api/companies/{cid}/secrets");

    let (status, created) = send(
        router.clone(),
        board_request(
            Method::POST,
            &base,
            Some(serde_json::json!({ "name": "STRICT_KEY", "value": "strict-value" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().expect("secret id").to_owned();

    // Agent resolve is refused in strict mode.
    let (status, _) = send(
        router.clone(),
        agent_request(
            Method::POST,
            &format!("{base}/resolve"),
            &agent_key,
            Some(serde_json::json!({ "name": "STRICT_KEY" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Agent get is refused for an existing id...
    let (status, _) = send(
        router.clone(),
        agent_request(Method::GET, &format!("{base}/{id}"), &agent_key, None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // ...and for a nonexistent id, so 403 does not oracle existence.
    let missing = "00000000-0000-0000-0000-000000000001";
    let (status, _) = send(
        router.clone(),
        agent_request(Method::GET, &format!("{base}/{missing}"), &agent_key, None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

async fn activity_actions(router: &axum::Router, cid: &str) -> Vec<String> {
    let (status, activity) = send(
        router.clone(),
        board_request(
            Method::GET,
            &format!("/api/companies/{cid}/activity?limit=500"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{activity}");
    activity
        .as_array()
        .expect("activity array")
        .iter()
        .filter_map(|row| row["action"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn create_patch_delete_write_audit_rows() {
    let router = router().await;
    let (cid, _agent_key) = company_and_agent_key(&router, "AUD").await;
    let base = format!("/api/companies/{cid}/secrets");

    let (status, created) = send(
        router.clone(),
        board_request(
            Method::POST,
            &base,
            Some(serde_json::json!({ "name": "AUDITED", "value": "audit-value" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().expect("secret id").to_owned();

    // Metadata-only PATCH (Phase 12 S3 flip): description
    // changes, value rotation lives on the rotate route.
    let (status, patched) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("{base}/{id}"),
            Some(serde_json::json!({ "description": "audit-value-2" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["description"], "audit-value-2");
    assert_eq!(patched["version"], 1);

    let (status, _) = send(
        router.clone(),
        board_request(Method::DELETE, &format!("{base}/{id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let actions = activity_actions(&router, &cid).await;
    for expected in ["secret.created", "secret.updated", "secret.deleted"] {
        assert!(
            actions.iter().any(|action| action == expected),
            "missing audit action {expected} in {actions:?}"
        );
    }
}
