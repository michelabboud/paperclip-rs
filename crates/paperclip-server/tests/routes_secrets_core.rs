//! Secrets-A core route tests (Phase 12 contract S3): rotate
//! route, metadata-only PATCH split, owner-only user-scope
//! reveal/resolve/metadata, agent catalog, and binding usage.
//! Loopback oneshot against in-memory SQLite created by each
//! test; no sockets are bound, no external delivery.

use std::net::{IpAddr, SocketAddr};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use paperclip_server::AppState;
use paperclip_server::auth::sha256_hex;
use paperclip_server::config::Config;
use paperclip_server::{routes_core, routes_issues, routes_secrets};
use serde_json::Value;
use tower::ServiceExt;
use uuid::Uuid;

fn loopback_peer() -> SocketAddr {
    SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
}

/// Router plus a live store handle (user/session seeding needs
/// direct store access; companies/agents go through the API).
async fn seeded(strict: bool) -> (axum::Router, paperclip_db::Store) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let home = std::env::temp_dir().join(format!(
        "paperclip-secrets-core-test-{}",
        std::process::id()
    ));
    let config = Config::from_getter(|key| match key {
        "PAPERCLIP_SECRETS_MASTER_KEY" => Some("01234567890123456789012345678901".to_owned()),
        "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
        "PAPERCLIP_SECRETS_STRICT_MODE" => strict.then(|| "true".to_owned()),
        _ => None,
    })
    .expect("local_trusted config");
    let state = AppState::new(store.clone(), config);
    let router = routes_core::routes()
        .merge(routes_issues::routes())
        .merge(routes_secrets::routes())
        .with_state(state);
    (router, store)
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

fn session_request(
    method: Method,
    uri: &str,
    body: Option<Value>,
    raw_token: &str,
) -> Request<Body> {
    let mut req = board_request(method, uri, body);
    req.headers_mut().insert(
        axum::http::header::COOKIE,
        format!("pc_session={raw_token}")
            .parse()
            .expect("cookie header"),
    );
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

async fn make_member_session(
    store: &paperclip_db::Store,
    cid: Uuid,
    name: &str,
    email: &str,
) -> (Uuid, String) {
    let user = store.create_user(name, email, None).await.expect("user");
    store
        .ensure_membership(cid, "user", &user.id.to_string(), Some("operator"))
        .await
        .expect("membership");
    let raw = format!("test-session-{}", Uuid::new_v4());
    store
        .create_session(
            user.id,
            &sha256_hex(&raw),
            paperclip_domain::now() + time::Duration::hours(4),
        )
        .await
        .expect("session");
    (user.id, raw)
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
async fn rotate_route_and_metadata_patch_split() {
    let (router, _store) = seeded(false).await;
    let (cid, agent_key) = company_and_agent_key(&router, "CORE").await;
    let base = format!("/api/companies/{cid}/secrets");

    let (status, created) = send(
        router.clone(),
        board_request(
            Method::POST,
            &base,
            Some(serde_json::json!({ "name": "ROTATED_KEY", "value": "alpha-value" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["key"], "ROTATED_KEY");
    assert_eq!(created["status"], "active");
    let id = created["id"].as_str().expect("secret id").to_owned();

    // PATCH never rotates: a value field is a loud 422.
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("{base}/{id}"),
            Some(serde_json::json!({ "value": "beta-value" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Metadata PATCH changes metadata only; version and value stay.
    let (status, patched) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("{base}/{id}"),
            Some(serde_json::json!({ "description": "rotated monthly" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["description"], "rotated monthly");
    assert_eq!(patched["version"], 1);
    assert!(patched.get("value").is_none());
    assert!(patched.get("ciphertext").is_none());

    let (status, resolved) = send(
        router.clone(),
        agent_request(
            Method::POST,
            &format!("{base}/resolve"),
            &agent_key,
            Some(serde_json::json!({ "name": "ROTATED_KEY" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resolved}");
    assert_eq!(resolved["value"], "alpha-value");
    assert_eq!(resolved["version"], 1);

    // Unknown rotate fields refuse loud; empty values refuse too.
    let (status, _) = send(
        router.clone(),
        board_request(
            Method::POST,
            &format!("{base}/{id}/rotate"),
            Some(serde_json::json!({ "value": "beta-value", "extra": true })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = send(
        router.clone(),
        agent_request(
            Method::POST,
            &format!("{base}/{id}/rotate"),
            &agent_key,
            Some(serde_json::json!({ "value": "beta-value" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Rotate route: version bumps, stamp lands, no value leaks.
    let (status, rotated) = send(
        router.clone(),
        board_request(
            Method::POST,
            &format!("{base}/{id}/rotate"),
            Some(serde_json::json!({ "value": "beta-value" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    assert_eq!(rotated["version"], 2);
    assert!(
        rotated["lastRotatedAt"]
            .as_str()
            .is_some_and(|s| s.ends_with('Z'))
    );
    assert!(rotated.get("value").is_none());

    let (status, resolved) = send(
        router.clone(),
        agent_request(
            Method::POST,
            &format!("{base}/resolve"),
            &agent_key,
            Some(serde_json::json!({ "name": "ROTATED_KEY" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resolved}");
    assert_eq!(resolved["value"], "beta-value");
    assert_eq!(resolved["version"], 2);

    let actions = activity_actions(&router, &cid).await;
    for expected in ["secret.created", "secret.updated", "secret.rotated"] {
        assert!(
            actions.iter().any(|action| action == expected),
            "missing audit action {expected} in {actions:?}"
        );
    }
}

#[tokio::test]
async fn user_scope_is_owner_only_for_board_actors() {
    let (router, store) = seeded(false).await;
    let (cid, agent_key) = company_and_agent_key(&router, "OWNR").await;
    let cid_uuid = Uuid::parse_str(&cid).expect("company uuid");
    let base = format!("/api/companies/{cid}/secrets");
    let (owner_id, owner_raw) =
        make_member_session(&store, cid_uuid, "Olga", "olga@example.com").await;
    let (_other_id, other_raw) =
        make_member_session(&store, cid_uuid, "Pete", "pete@example.com").await;

    // Owner creates a user-scope secret; the row is stamped with
    // the creator as owner.
    let (status, created) = send(
        router.clone(),
        session_request(
            Method::POST,
            &base,
            Some(serde_json::json!({
                "name": "PERSONAL_TOKEN",
                "value": "personal-value",
                "scope": "user",
            })),
            &owner_raw,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().expect("secret id").to_owned();

    // Owner: metadata, reveal, and resolve all work.
    let (status, meta) = send(
        router.clone(),
        session_request(Method::GET, &format!("{base}/{id}"), None, &owner_raw),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{meta}");
    assert_eq!(meta["ownerUserId"], owner_id.to_string());
    let (status, revealed) = send(
        router.clone(),
        session_request(
            Method::GET,
            &format!("{base}/{id}?reveal=true"),
            None,
            &owner_raw,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{revealed}");
    assert_eq!(revealed["value"], "personal-value");
    let (status, resolved) = send(
        router.clone(),
        session_request(
            Method::POST,
            &format!("{base}/resolve"),
            Some(serde_json::json!({ "name": "PERSONAL_TOKEN", "scope": "user" })),
            &owner_raw,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resolved}");
    assert_eq!(resolved["value"], "personal-value");

    // Any other board actor: 404 everywhere (no existence oracle),
    // and the secret is absent from their list.
    for (method, uri, body) in [
        (Method::GET, format!("{base}/{id}"), None),
        (Method::GET, format!("{base}/{id}?reveal=true"), None),
        (
            Method::POST,
            format!("{base}/resolve"),
            Some(serde_json::json!({ "name": "PERSONAL_TOKEN", "scope": "user" })),
        ),
        (
            Method::PATCH,
            format!("{base}/{id}"),
            Some(serde_json::json!({ "description": "hijack" })),
        ),
        (Method::DELETE, format!("{base}/{id}"), None),
    ] {
        let (status, denied) = send(
            router.clone(),
            session_request(method, &uri, body, &other_raw),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{denied}");
    }
    let (status, list) = send(
        router.clone(),
        session_request(Method::GET, &base, None, &other_raw),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert!(
        !list.to_string().contains("PERSONAL_TOKEN"),
        "other board list must hide user-scope names: {list}"
    );

    // Rotate and usage are company-scope only, even for the owner.
    let (status, _) = send(
        router.clone(),
        session_request(
            Method::POST,
            &format!("{base}/{id}/rotate"),
            Some(serde_json::json!({ "value": "rotated-personal" })),
            &owner_raw,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(
        router.clone(),
        session_request(Method::GET, &format!("{base}/{id}/usage"), None, &owner_raw),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Agents: resolve 404, minimal get 404, list hides the name.
    let (status, _) = send(
        router.clone(),
        agent_request(
            Method::POST,
            &format!("{base}/resolve"),
            &agent_key,
            Some(serde_json::json!({ "name": "PERSONAL_TOKEN", "scope": "user" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(
        router.clone(),
        agent_request(Method::GET, &format!("{base}/{id}"), &agent_key, None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, agent_list) = send(
        router.clone(),
        agent_request(Method::GET, &base, &agent_key, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{agent_list}");
    assert!(
        !agent_list.to_string().contains("PERSONAL_TOKEN"),
        "agent list must hide user-scope names: {agent_list}"
    );
}

#[tokio::test]
async fn catalog_and_usage_reads() {
    let (router, _store) = seeded(false).await;
    let (cid, agent_key) = company_and_agent_key(&router, "CATL").await;
    let base = format!("/api/companies/{cid}/secrets");

    let (status, created) = send(
        router.clone(),
        board_request(
            Method::POST,
            &base,
            Some(serde_json::json!({ "name": "CATALOG_KEY", "value": "catalog-value" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().expect("secret id").to_owned();
    let (status, _) = send(
        router.clone(),
        board_request(
            Method::POST,
            &base,
            Some(serde_json::json!({
                "name": "CATALOG_PERSONAL",
                "value": "personal-catalog-value",
                "scope": "user",
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // Agent catalog: company-scope metadata only, no values.
    let (status, catalog) = send(
        router.clone(),
        agent_request(Method::GET, &format!("{base}/catalog"), &agent_key, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{catalog}");
    let items = catalog.as_array().expect("catalog array");
    assert_eq!(items.len(), 1, "{catalog}");
    assert_eq!(items[0]["id"], id);
    assert_eq!(items[0]["name"], "CATALOG_KEY");
    assert_eq!(items[0]["key"], "CATALOG_KEY");
    assert_eq!(items[0]["status"], "active");
    assert!(items[0].get("value").is_none());
    assert!(items[0].get("ciphertext").is_none());
    assert!(!catalog.to_string().contains("personal-catalog-value"));

    // Board usage: empty bindings until something binds the secret.
    let (status, usage) = send(
        router.clone(),
        board_request(Method::GET, &format!("{base}/{id}/usage"), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{usage}");
    assert_eq!(usage["secretId"], id);
    assert_eq!(usage["bindings"].as_array().expect("bindings").len(), 0);

    // Agents cannot read usage.
    let (status, _) = send(
        router.clone(),
        agent_request(Method::GET, &format!("{base}/{id}/usage"), &agent_key, None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn strict_mode_agent_catalog_is_refused() {
    let (router, _store) = seeded(true).await;
    let (cid, agent_key) = company_and_agent_key(&router, "STRC").await;
    let base = format!("/api/companies/{cid}/secrets");
    let (status, _) = send(
        router.clone(),
        agent_request(Method::GET, &format!("{base}/catalog"), &agent_key, None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
