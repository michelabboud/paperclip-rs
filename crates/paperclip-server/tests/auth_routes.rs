//! Auth route tests (Phase 1.5): sign-up/sign-in/session/profile,
//! disabled sign-up, the board-claim flow, and board-key company scope.
//! Routers are assembled directly from the route modules (the host
//! guard in `app()` is covered by foundation tests); each test uses a
//! distinct peer IP so the shared rate limiter never couples tests.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode};
use paperclip_server::auth::sha256_hex;
use paperclip_server::config::Config;
use paperclip_server::{
    AppState, routes_access, routes_auth, routes_core, routes_environments, routes_live,
    routes_plugins, routes_workspace_preferences,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const TEST_SECRET: &str = "test-signing-secret-0123456789";

fn config_authenticated(extra: &[(&str, &str)]) -> Config {
    let mut vars: HashMap<&str, String> = HashMap::new();
    vars.insert("PAPERCLIP_DEPLOYMENT_MODE", "authenticated".to_owned());
    vars.insert("PAPERCLIP_SIGNING_SECRET", TEST_SECRET.to_owned());
    // Authenticated mode defaults sign-up disabled; most tests exercise
    // multiple accounts, so opt back in unless overridden below.
    vars.insert("PAPERCLIP_AUTH_DISABLE_SIGN_UP", "false".to_owned());
    for (key, value) in extra {
        vars.insert(key, (*value).to_owned());
    }
    Config::from_getter(|key| vars.get(key).cloned()).expect("test config")
}

fn config_local() -> Config {
    Config::from_getter(|_| None).expect("local config")
}

async fn state_with(config: Config) -> (AppState, paperclip_db::Store) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let state = AppState::new(store.clone(), config);
    (state, store)
}

fn router(state: AppState) -> Router {
    Router::new()
        .merge(routes_auth::routes())
        .merge(routes_access::routes())
        .merge(routes_core::routes())
        .merge(routes_environments::routes())
        .merge(routes_live::routes())
        .merge(routes_plugins::routes())
        .merge(routes_workspace_preferences::routes())
        .with_state(state)
}

fn peer(last_octet: u8) -> SocketAddr {
    SocketAddr::new(IpAddr::from([127, 0, 0, last_octet]), 49152)
}

fn request(method: &str, uri: &str, peer: SocketAddr) -> Request<Body> {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .body(Body::empty())
        .expect("request");
    req.extensions_mut().insert(ConnectInfo(peer));
    req
}

fn with_header(mut req: Request<Body>, name: &'static str, value: &str) -> Request<Body> {
    req.headers_mut()
        .insert(name, value.parse().expect("header value"));
    req
}

fn with_body(mut req: Request<Body>, body: Body) -> Request<Body> {
    *req.body_mut() = body;
    req
}

fn json_request(method: &str, uri: &str, peer: SocketAddr, body: &Value) -> Request<Body> {
    with_body(
        with_header(
            request(method, uri, peer),
            "content-type",
            "application/json",
        ),
        Body::from(body.to_string()),
    )
}

async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value, HeaderMap) {
    let response = router.oneshot(req).await.expect("oneshot");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value, headers)
}

fn cookie_from(headers: &HeaderMap) -> String {
    headers
        .get("set-cookie")
        .expect("set-cookie header")
        .to_str()
        .expect("cookie text")
        .split(';')
        .next()
        .expect("cookie pair")
        .trim()
        .to_owned()
}

async fn sign_up(
    router: Router,
    peer: SocketAddr,
    name: &str,
    email: &str,
    password: &str,
) -> (StatusCode, Value, HeaderMap) {
    send(
        router,
        json_request(
            "POST",
            "/api/auth/sign-up",
            peer,
            &json!({ "name": name, "email": email, "password": password }),
        ),
    )
    .await
}

#[tokio::test]
async fn run_token_requires_the_named_responsible_users_active_membership() {
    let (state, store) = state_with(config_authenticated(&[])).await;
    let company = store.create_company("Runs", "RUNS").await.unwrap();
    let user = store
        .create_user("Owner", "owner@example.test", None)
        .await
        .unwrap();
    let membership = store
        .ensure_membership(company.id, "user", &user.id.to_string(), Some("owner"))
        .await
        .unwrap();
    let agent = store
        .create_agent(
            company.id,
            "Runner",
            paperclip_domain::AgentRole::Engineer,
            &paperclip_domain::AdapterType::new("process").unwrap(),
            &json!({}),
            None,
            false,
        )
        .await
        .unwrap();
    let run = Uuid::new_v4();
    sqlx::query("INSERT INTO heartbeat_runs (id, company_id, agent_id, status, responsible_user_id, created_at, updated_at)
                 VALUES (?, ?, ?, 'running', ?, ?, ?)")
        .bind(run.to_string()).bind(company.id.to_string()).bind(agent.id.to_string()).bind(user.id.to_string())
        .bind("2026-01-01T00:00:00Z").bind("2026-01-01T00:00:00Z").execute(store.pool()).await.unwrap();
    let token = paperclip_server::services::run_token::mint_run_token(
        TEST_SECRET.as_bytes(),
        &state.config.instance_id,
        agent.id,
        company.id,
        run,
        &user.id.to_string(),
    );
    store
        .set_run_token(
            run,
            &sha256_hex(&token),
            paperclip_domain::now() + time::Duration::hours(1),
        )
        .await
        .unwrap();
    let router = paperclip_server::app(state);
    let get = || {
        with_header(
            request("GET", &format!("/api/agents/{}", agent.id), peer(80)),
            "authorization",
            &format!("Bearer {token}"),
        )
    };
    let (status, body, _) = send(router.clone(), get()).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let membership_id = membership["id"].as_str().unwrap().parse().unwrap();
    store
        .archive_member_tx(company.id, membership_id)
        .await
        .unwrap();
    let (status, body, _) = send(router.clone(), get()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        body["error"],
        "Responsible user is unavailable for this company"
    );

    // A row without a person falls back to the token's signed claim,
    // and the person it names is checked the same way.
    sqlx::query("UPDATE heartbeat_runs SET responsible_user_id = NULL WHERE id = ?")
        .bind(run.to_string())
        .execute(store.pool())
        .await
        .unwrap();
    let (status, body, _) = send(router.clone(), get()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // A run without a person (the heartbeat mints "unknown") keeps
    // today's token behavior.
    let unattributed = paperclip_server::services::run_token::mint_run_token(
        TEST_SECRET.as_bytes(),
        "default",
        agent.id,
        company.id,
        run,
        "unknown",
    );
    store
        .set_run_token(
            run,
            &sha256_hex(&unattributed),
            paperclip_domain::now() + time::Duration::hours(1),
        )
        .await
        .unwrap();
    let (status, body, _) = send(
        router,
        with_header(
            request("GET", &format!("/api/agents/{}", agent.id), peer(80)),
            "authorization",
            &format!("Bearer {unattributed}"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn sign_up_first_user_is_admin_and_cookie_works() {
    let (state, _store) = state_with(config_authenticated(&[])).await;
    let router = router(state);
    let (status, body, headers) = sign_up(
        router.clone(),
        peer(11),
        "Ada",
        "ada@example.com",
        "password-1",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["user"]["isInstanceAdmin"], true);
    let cookie = cookie_from(&headers);
    assert!(cookie.starts_with("pc_session="), "{cookie}");
    let raw_set_cookie = headers.get("set-cookie").unwrap().to_str().unwrap();
    assert!(raw_set_cookie.contains("HttpOnly"), "{raw_set_cookie}");
    assert!(
        raw_set_cookie.contains("Max-Age=2592000"),
        "{raw_set_cookie}"
    );

    let req = with_header(
        request("GET", "/api/auth/get-session", peer(11)),
        "cookie",
        &cookie,
    );
    let (status, body, _headers) = send(router.clone(), req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["user"]["email"], "ada@example.com");
    assert_eq!(body["session"]["userId"], body["user"]["id"]);
    assert!(
        body["session"]["expiresAt"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );

    let req = with_header(
        request("GET", "/api/auth/profile", peer(11)),
        "cookie",
        &cookie,
    );
    let (status, body, _headers) = send(router, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["user"]["name"], "Ada");
}

#[tokio::test]
async fn sign_up_second_user_is_not_admin_and_duplicate_email_conflicts() {
    let (state, _store) = state_with(config_authenticated(&[])).await;
    let router = router(state);
    let (status, _, _) = sign_up(
        router.clone(),
        peer(12),
        "Ada",
        "ada@example.com",
        "password-1",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, body, _) = sign_up(
        router.clone(),
        peer(13),
        "Bob",
        "bob@example.com",
        "password-2",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["user"]["isInstanceAdmin"], false);

    let (status, _body, _) = sign_up(
        router.clone(),
        peer(14),
        "Ada2",
        "ada@example.com",
        "password-3",
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, _body, _) = sign_up(
        router.clone(),
        peer(15),
        "Short",
        "short@example.com",
        "short",
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn sign_in_wrong_password_is_401_and_correct_sets_cookie() {
    let (state, _store) = state_with(config_authenticated(&[])).await;
    let router = router(state);
    let (status, _, _) = sign_up(
        router.clone(),
        peer(16),
        "Ada",
        "ada@example.com",
        "password-1",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _body, headers) = send(
        router.clone(),
        json_request(
            "POST",
            "/api/auth/sign-in",
            peer(16),
            &json!({ "email": "ada@example.com", "password": "wrong-password" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(headers.get("set-cookie").is_none());

    let (status, body, headers) = send(
        router.clone(),
        json_request(
            "POST",
            "/api/auth/sign-in",
            peer(16),
            &json!({ "email": "ada@example.com", "password": "password-1" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(cookie_from(&headers).starts_with("pc_session="));

    // Sign-out is idempotent and kills the session.
    let cookie = cookie_from(&headers);
    let req = with_header(
        request("POST", "/api/auth/sign-out", peer(16)),
        "cookie",
        &cookie,
    );
    let (status, body, cleared) = send(router.clone(), req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert!(
        cleared
            .get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("Max-Age=0")
    );

    let req = with_header(
        request("GET", "/api/auth/get-session", peer(16)),
        "cookie",
        &cookie,
    );
    let (status, body, _headers) = send(router, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, Value::Null);
}

#[tokio::test]
async fn get_session_without_cookie_is_null() {
    let (state, _store) = state_with(config_authenticated(&[])).await;
    let (status, body, _headers) = send(
        router(state),
        request("GET", "/api/auth/get-session", peer(17)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, Value::Null);
}

#[tokio::test]
async fn patch_profile_via_cookie_persists() {
    let (state, _store) = state_with(config_authenticated(&[])).await;
    let router = router(state);
    let (_status, _body, headers) = sign_up(
        router.clone(),
        peer(18),
        "Ada",
        "ada@example.com",
        "password-1",
    )
    .await;
    let cookie = cookie_from(&headers);

    let req = with_header(
        json_request(
            "PATCH",
            "/api/auth/profile",
            peer(18),
            &json!({ "name": "Ada Lovelace" }),
        ),
        "cookie",
        &cookie,
    );
    let (status, body, _headers) = send(router.clone(), req).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user"]["name"], "Ada Lovelace");

    let req = with_header(
        request("GET", "/api/auth/profile", peer(18)),
        "cookie",
        &cookie,
    );
    let (status, body, _headers) = send(router.clone(), req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["user"]["name"], "Ada Lovelace");

    // Image: a string sets it, an absent field keeps it, explicit
    // null clears it.
    let patch_image = |value: Value| {
        with_header(
            json_request("PATCH", "/api/auth/profile", peer(18), &value),
            "cookie",
            &cookie,
        )
    };
    let (status, body, _headers) = send(
        router.clone(),
        patch_image(json!({ "image": "https://example.com/ada.png" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user"]["image"], "https://example.com/ada.png");

    let (status, body, _headers) = send(router.clone(), patch_image(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user"]["image"], "https://example.com/ada.png");

    let (status, body, _headers) = send(router, patch_image(json!({ "image": null }))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user"]["image"], Value::Null);
}

#[tokio::test]
async fn sign_up_disabled_blocks_after_bootstrap_allows_first() {
    let config = config_authenticated(&[("PAPERCLIP_AUTH_DISABLE_SIGN_UP", "true")]);
    let (state, _store) = state_with(config).await;
    let router = router(state);
    // Bootstrap: with zero users the first sign-up is always allowed,
    // even with sign-up disabled, so a fresh instance can create its
    // first admin.
    let (status, body, _headers) = sign_up(
        router.clone(),
        peer(19),
        "Ada",
        "ada@example.com",
        "password-1",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["user"]["isInstanceAdmin"], true);

    // Once a user exists, disabled sign-up refuses further sign-ups.
    let (status, _body, _headers) =
        sign_up(router, peer(20), "Bob", "bob@example.com", "password-2").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn board_claim_flow_end_to_end() {
    let (state, store) = state_with(config_local()).await;
    let router = router(state);
    let company = store.create_company("Acme", "ACM").await.expect("company");

    // The implicit local board mints a claim.
    let req = json_request(
        "POST",
        "/api/auth/board-claim",
        peer(21),
        &json!({ "expiresHours": 24 }),
    );
    let (status, body, _headers) = send(router.clone(), req).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = body["token"].as_str().expect("claim token").to_owned();
    let code = body["code"].as_str().expect("claim code").to_owned();
    assert_eq!(code.len(), 6);
    assert!(body["expiresAt"].as_str().is_some_and(|s| !s.is_empty()));

    // Unauthenticated validity probe, then a wrong code is refused.
    let (status, body, _headers) = send(
        router.clone(),
        request("GET", &format!("/api/board-claim/{token}"), peer(22)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["valid"], true);

    let wrong_code = if code == "000000" { "000001" } else { "000000" };
    let (status, _body, _headers) = send(
        router.clone(),
        json_request(
            "POST",
            &format!("/api/board-claim/{token}/claim"),
            peer(23),
            &json!({
                "name": "Grace", "email": "grace@example.com",
                "password": "password-9", "code": wrong_code,
            }),
        ),
    )
    .await;
    // Bad codes are indistinguishable from a missing claim (404).
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Correct redemption: first admin, session cookie, owner membership.
    let (status, body, headers) = send(
        router.clone(),
        json_request(
            "POST",
            &format!("/api/board-claim/{token}/claim"),
            peer(24),
            &json!({
                "name": "Grace", "email": "grace@example.com",
                "password": "password-9", "code": code,
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["user"]["isInstanceAdmin"], true);
    let user_id = body["user"]["id"].as_str().expect("user id").to_owned();
    let cookie = cookie_from(&headers);

    let (status, _body, _headers) = send(
        router.clone(),
        request("GET", &format!("/api/board-claim/{token}"), peer(25)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "used claim must be gone");

    // Second redemption of the same claim is indistinguishable 404.
    let (status, _body, _headers) = send(
        router.clone(),
        json_request(
            "POST",
            &format!("/api/board-claim/{token}/claim"),
            peer(27),
            &json!({
                "name": "Grace Again", "email": "grace-again@example.com",
                "password": "password-9", "code": code,
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "second use must be 404");

    let memberships: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM company_memberships WHERE principal_id = ? AND company_id = ?",
    )
    .bind(&user_id)
    .bind(company.id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("membership count");
    assert_eq!(memberships, 1);

    // A session instance admin may mint further claims.
    let req = with_body(
        with_header(
            with_header(
                request("POST", "/api/auth/board-claim", peer(26)),
                "cookie",
                &cookie,
            ),
            "content-type",
            "application/json",
        ),
        Body::from("{}"),
    );
    let (status, body, _headers) = send(router.clone(), req).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // A session user who is not an instance admin may not mint claims
    // once an instance admin exists.
    let (status, _body, headers) = sign_up(
        router.clone(),
        peer(28),
        "Henry",
        "henry@example.com",
        "password-3",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let henry_cookie = cookie_from(&headers);
    let req = with_body(
        with_header(
            with_header(
                request("POST", "/api/auth/board-claim", peer(29)),
                "cookie",
                &henry_cookie,
            ),
            "content-type",
            "application/json",
        ),
        Body::from("{}"),
    );
    let (status, _body, _headers) = send(router, req).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn second_sign_up_user_is_not_board_over_unrelated_company() {
    let (state, store) = state_with(config_authenticated(&[])).await;
    let router = router(state);
    let company = store.create_company("Acme", "ACM").await.expect("company");

    // First user: instance admin, reaches every company.
    let (status, _body, headers) = sign_up(
        router.clone(),
        peer(61),
        "Ada",
        "ada@example.com",
        "password-1",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let admin_cookie = cookie_from(&headers);

    // Second user: plain board session, admin over nothing.
    let (status, body, headers) = sign_up(
        router.clone(),
        peer(62),
        "Bob",
        "bob@example.com",
        "password-2",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["user"]["isInstanceAdmin"], false);
    let bob_id = body["user"]["id"].as_str().expect("bob id").to_owned();
    let bob_cookie = cookie_from(&headers);

    let get_company = |cookie: String, octet: u8| {
        with_header(
            request(
                "GET",
                &format!("/api/companies/{}", company.id),
                peer(octet),
            ),
            "cookie",
            &cookie,
        )
    };

    let (status, _body, _headers) = send(router.clone(), get_company(admin_cookie, 63)).await;
    assert_eq!(status, StatusCode::OK, "instance admin reaches the company");

    // Open sign-up must not mint a superuser: Bob is not a member, so
    // the company answers 404 (no existence oracle).
    let (status, _body, _headers) = send(router.clone(), get_company(bob_cookie.clone(), 64)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Granting Bob a membership makes the same request succeed.
    sqlx::query(
        "INSERT INTO company_memberships \
         (id, company_id, principal_type, principal_id, status, membership_role, created_at, updated_at) \
         VALUES (?, ?, 'user', ?, 'active', 'member', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(company.id.to_string())
    .bind(&bob_id)
    .execute(store.pool())
    .await
    .expect("membership row");

    let (status, _body, _headers) = send(router, get_company(bob_cookie, 65)).await;
    assert_eq!(status, StatusCode::OK, "member reaches the company");
}

#[tokio::test]
async fn board_claim_bad_codes_eventually_lock_the_claim() {
    let (state, _store) = state_with(config_local()).await;
    let router = router(state);

    let req = json_request(
        "POST",
        "/api/auth/board-claim",
        peer(71),
        &json!({ "expiresHours": 24 }),
    );
    let (status, body, _headers) = send(router.clone(), req).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = body["token"].as_str().expect("claim token").to_owned();
    let code = body["code"].as_str().expect("claim code").to_owned();
    let wrong_code = if code == "000000" { "000001" } else { "000000" };

    // Ten bad codes (distinct peers: the per-IP claim limiter would
    // otherwise trip first). Each is an indistinguishable 404.
    for octet in 72u8..82 {
        let (status, _body, _headers) = send(
            router.clone(),
            json_request(
                "POST",
                &format!("/api/board-claim/{token}/claim"),
                peer(octet),
                &json!({
                    "name": "Mallory", "email": "mallory@example.com",
                    "password": "password-9", "code": wrong_code,
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "bad code {octet}");
    }

    // Attempts exhausted: even the correct code now answers 404.
    let (status, _body, _headers) = send(
        router,
        json_request(
            "POST",
            &format!("/api/board-claim/{token}/claim"),
            peer(82),
            &json!({
                "name": "Mallory", "email": "mallory@example.com",
                "password": "password-9", "code": code,
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn board_key_authenticates_and_company_scope_restricts() {
    let (state, store) = state_with(config_authenticated(&[])).await;
    let router = router(state);
    let (status, body, _headers) = sign_up(
        router.clone(),
        peer(31),
        "Ada",
        "ada@example.com",
        "password-1",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let user_id = body["user"]["id"].as_str().expect("user id").to_owned();

    let company_a = store
        .create_company("Alpha", "ALP")
        .await
        .expect("company a");
    let company_b = store
        .create_company("Beta", "BET")
        .await
        .expect("company b");
    store
        .ensure_membership(company_a.id, "user", &user_id, Some("operator"))
        .await
        .expect("key owner's membership");

    let raw_key = "board-key-for-scope-test";
    sqlx::query(
        "INSERT INTO board_api_keys (id, user_id, company_id, name, key_hash, created_at) \
         VALUES (?, ?, ?, 'scope-test', ?, '2026-01-01T00:00:00.000Z')",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(&user_id)
    .bind(company_a.id.to_string())
    .bind(sha256_hex(raw_key))
    .execute(store.pool())
    .await
    .expect("board key row");

    let auth_header = format!("Bearer {raw_key}");
    let scoped =
        |uri: &str| with_header(request("GET", uri, peer(32)), "authorization", &auth_header);

    let (status, body, _headers) = send(router.clone(), scoped("/api/auth/profile")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user"]["email"], "ada@example.com");

    let (status, body, _headers) = send(
        router.clone(),
        scoped(&format!("/api/companies/{}", company_a.id)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, _body, _headers) = send(
        router.clone(),
        scoped(&format!("/api/companies/{}", company_b.id)),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "scoped key must not reach company B"
    );

    // A company-scoped board key may not mint board claims.
    let req = with_body(
        with_header(
            with_header(
                request("POST", "/api/auth/board-claim", peer(33)),
                "authorization",
                &auth_header,
            ),
            "content-type",
            "application/json",
        ),
        Body::from("{}"),
    );
    let (status, _body, _headers) = send(router.clone(), req).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // A read-only scoped key (scopes ["read"]) may read its company
    // but mutating methods are refused at extraction.
    let raw_read_key = "board-key-read-only-test";
    sqlx::query(
        "INSERT INTO board_api_keys (id, user_id, company_id, name, key_hash, scopes, created_at) \
         VALUES (?, ?, ?, 'ro-test', ?, '[\"read\"]', '2026-01-01T00:00:00.000Z')",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(&user_id)
    .bind(company_a.id.to_string())
    .bind(sha256_hex(raw_read_key))
    .execute(store.pool())
    .await
    .expect("read-only board key row");
    let ro_header = format!("Bearer {raw_read_key}");

    let (status, body, _headers) = send(
        router.clone(),
        with_header(
            request("GET", &format!("/api/companies/{}", company_a.id), peer(34)),
            "authorization",
            &ro_header,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, _body, _headers) = send(
        router,
        with_header(
            json_request(
                "PATCH",
                "/api/auth/profile",
                peer(35),
                &json!({ "name": "Nope" }),
            ),
            "authorization",
            &ro_header,
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "read-only key must not mutate"
    );
}

type Credential<'a> = (&'static str, &'a str);

async fn key_fixture(
    store: &paperclip_db::Store,
    user_id: Uuid,
    scope: Option<Uuid>,
    scopes: Option<&str>,
    locked_profile: Option<&str>,
) -> String {
    let raw = Uuid::new_v4().to_string();
    store
        .create_board_key(
            user_id,
            scope,
            "regression",
            &sha256_hex(&raw),
            scopes,
            locked_profile,
            None,
        )
        .await
        .expect("board key");
    format!("Bearer {raw}")
}

async fn company_request(
    router: &Router,
    cid: Uuid,
    method: &str,
    credential: Credential<'_>,
) -> (StatusCode, Value) {
    let uri = format!("/api/companies/{cid}");
    let req = if method == "PATCH" {
        json_request(method, &uri, peer(36), &json!({ "name": "Updated" }))
    } else {
        request(method, &uri, peer(36))
    };
    let (status, body, _) =
        send(router.clone(), with_header(req, credential.0, credential.1)).await;
    (status, body)
}

async fn company_ws_status(router: &Router, cid: Uuid, credential: Credential<'_>) -> StatusCode {
    let req = [
        ("connection", "Upgrade"),
        ("upgrade", "websocket"),
        ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ("sec-websocket-version", "13"),
        credential,
    ]
    .into_iter()
    .fold(
        request("GET", &format!("/api/companies/{cid}/events/ws"), peer(36)),
        |req, (name, value)| with_header(req, name, value),
    );
    send(router.clone(), req).await.0
}

async fn assert_company_access(
    router: &Router,
    cid: Uuid,
    credential: Credential<'_>,
    read: StatusCode,
    write: StatusCode,
) {
    let mut failures = Vec::new();
    for (method, expected) in [("GET", read), ("HEAD", read), ("PATCH", write)] {
        let (status, body) = company_request(router, cid, method, credential).await;
        if status != expected {
            failures.push(format!("{method}: {status}, expected {expected} ({body})"));
        }
    }
    // Without a socket, Axum's 426 proves that the real WebSocket
    // extractor granted access and reached the transport upgrade.
    let upgrade = if read == StatusCode::OK {
        StatusCode::UPGRADE_REQUIRED
    } else {
        read
    };
    let status = company_ws_status(router, cid, credential).await;
    if status != upgrade {
        failures.push(format!("WebSocket: {status}, expected {upgrade}"));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

async fn company_access_fixture() -> (Router, paperclip_db::Store, Uuid, Uuid, Uuid) {
    let (state, store) = state_with(config_authenticated(&[])).await;
    let own = store.create_company("Alpha", "ALP").await.expect("own");
    let other = store.create_company("Beta", "BET").await.expect("other");
    let user = store
        .create_user("Ada", "ada@example.com", None)
        .await
        .expect("owner");
    store
        .ensure_membership(own.id, "user", &user.id.to_string(), Some("operator"))
        .await
        .expect("operator membership");
    (router(state), store, user.id, own.id, other.id)
}

#[tokio::test]
async fn unscoped_board_key_respects_owners_company_access() {
    let (router, store, user, own, other) = company_access_fixture().await;
    let bearer = key_fixture(&store, user, None, None, None).await;
    let credential = ("authorization", bearer.as_str());
    assert_company_access(&router, own, credential, StatusCode::OK, StatusCode::OK).await;
    assert_company_access(
        &router,
        other,
        credential,
        StatusCode::NOT_FOUND,
        StatusCode::NOT_FOUND,
    )
    .await;
}

#[tokio::test]
async fn company_requests_hide_whether_an_inaccessible_id_exists() {
    let (router, store, user, _, other) = company_access_fixture().await;
    let token = "company-visibility-session";
    store
        .create_session(
            user,
            &sha256_hex(token),
            paperclip_domain::now() + time::Duration::hours(1),
        )
        .await
        .expect("session");
    let cookie = format!("pc_session={token}");
    for company in [other, Uuid::new_v4()] {
        for method in ["GET", "PATCH"] {
            let (status, body) =
                company_request(&router, company, method, ("cookie", &cookie)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method}: {body}");
            assert_eq!(body["error"], "resource not found", "{method}: {body}");
        }
    }
}

#[tokio::test]
async fn board_key_company_directory_lists_only_reachable_companies() {
    let (router, store, user, own, _) = company_access_fixture().await;
    let bearer = key_fixture(&store, user, None, None, None).await;
    let (status, body, _) = send(
        router,
        with_header(
            request("GET", "/api/companies", peer(36)),
            "authorization",
            &bearer,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ids: Vec<_> = body
        .as_array()
        .expect("company list")
        .iter()
        .map(|company| company["id"].clone())
        .collect();
    assert_eq!(ids, vec![json!(own)]);
}

#[tokio::test]
async fn unrestricted_admin_board_key_retains_instance_access() {
    let (router, store, user, own, other) = company_access_fixture().await;
    assert!(store.claim_first_admin(user).await.expect("claim admin"));
    store
        .set_user_company_access_tx(user, own, false)
        .await
        .unwrap();
    let bearer = key_fixture(&store, user, None, None, None).await;
    let credential = ("authorization", bearer.as_str());
    assert_company_access(&router, own, credential, StatusCode::OK, StatusCode::OK).await;
    assert_company_access(&router, other, credential, StatusCode::OK, StatusCode::OK).await;
    for (uri, count) in [
        ("/api/companies", 2),
        ("/api/companies?scope=accessible", 0),
    ] {
        let (status, body, _) = send(
            router.clone(),
            with_header(request("GET", uri, peer(36)), credential.0, credential.1),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().unwrap().len(), count, "{uri}");
    }
    // Exercise a route that checks the administrator flag explicitly.
    let (status, body, _) = send(
        router,
        with_header(
            json_request("PATCH", "/api/instance/settings", peer(36), &json!({})),
            credential.0,
            credential.1,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn accessible_company_directory_filters_instance_administrators_by_membership() {
    let (router, store, user, own, other) = company_access_fixture().await;
    assert!(store.claim_first_admin(user).await.expect("claim admin"));
    let bearer = key_fixture(&store, user, None, None, None).await;
    for (query, expected) in [("", vec![own, other]), ("?scope=accessible", vec![own])] {
        let (status, body, _) = send(
            router.clone(),
            with_header(
                request("GET", &format!("/api/companies{query}"), peer(36)),
                "authorization",
                &bearer,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let ids: Vec<_> = body
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].clone())
            .collect();
        assert_eq!(ids, expected.iter().map(|id| json!(id)).collect::<Vec<_>>());
    }
}

#[tokio::test]
async fn locked_profile_and_present_scopes_disable_board_key_instance_access() {
    let (router, store, user, own, other) = company_access_fixture().await;
    assert!(store.claim_first_admin(user).await.expect("claim admin"));
    let mut failures = Vec::new();
    for (scopes, profile) in [
        (Some("[]"), None),
        (Some("[\"write\"]"), None),
        (None, Some("operator")),
    ] {
        let bearer = key_fixture(&store, user, None, scopes, profile).await;
        let credential = ("authorization", bearer.as_str());
        assert_company_access(&router, own, credential, StatusCode::OK, StatusCode::OK).await;
        for method in ["GET", "PATCH"] {
            let (status, _) = company_request(&router, other, method, credential).await;
            if status != StatusCode::NOT_FOUND {
                failures.push(format!("{scopes:?}/{profile:?} {method}: {status}"));
            }
        }
        let status = company_ws_status(&router, other, credential).await;
        if status != StatusCode::NOT_FOUND {
            failures.push(format!("{scopes:?}/{profile:?} WebSocket: {status}"));
        }
        let (status, body, _) = send(
            router.clone(),
            with_header(
                request("GET", "/api/cli-auth/me", peer(36)),
                credential.0,
                credential.1,
            ),
        )
        .await;
        if status != StatusCode::OK || body["isInstanceAdmin"] != false {
            failures.push(format!(
                "{scopes:?}/{profile:?} CLI profile: {status} {body}"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "expected 404:\n{}",
        failures.join("\n")
    );
}

#[tokio::test]
async fn company_scoped_board_key_loses_access_after_membership_suspension_or_removal() {
    let (router, store, user, own, other) = company_access_fixture().await;
    assert!(store.claim_first_admin(user).await.expect("claim admin"));
    let bearer = key_fixture(&store, user, Some(own), None, None).await;
    let credential = ("authorization", bearer.as_str());
    assert_company_access(&router, own, credential, StatusCode::OK, StatusCode::OK).await;
    assert_company_access(
        &router,
        other,
        credential,
        StatusCode::NOT_FOUND,
        StatusCode::NOT_FOUND,
    )
    .await;
    let mut failures = Vec::new();
    for (state, sql) in [
        (
            "suspended",
            "UPDATE company_memberships SET status = 'suspended' WHERE company_id = ? AND principal_type = 'user' AND principal_id = ?",
        ),
        (
            "removed",
            "DELETE FROM company_memberships WHERE company_id = ? AND principal_type = 'user' AND principal_id = ?",
        ),
    ] {
        sqlx::query(sql)
            .bind(own.to_string())
            .bind(user.to_string())
            .execute(store.pool())
            .await
            .expect("change membership");
        for method in ["GET", "PATCH"] {
            let (status, _) = company_request(&router, own, method, credential).await;
            if status != StatusCode::NOT_FOUND {
                failures.push(format!("{state} {method}: {status}"));
            }
        }
        let status = company_ws_status(&router, own, credential).await;
        if status != StatusCode::NOT_FOUND {
            failures.push(format!("{state} WebSocket: {status}"));
        }
    }
    assert!(
        failures.is_empty(),
        "expected 404:\n{}",
        failures.join("\n")
    );
}

#[tokio::test]
async fn orphaned_board_key_is_unauthorized_after_owner_deletion() {
    let (router, store, user, own, _) = company_access_fixture().await;
    let bearer = key_fixture(&store, user, Some(own), Some("[\"read\"]"), None).await;
    // The usual foreign-key cascade removes the key. Simulate a store
    // with a dangling credential to exercise the extraction check.
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(store.pool())
        .await
        .expect("disable cascade for fixture");
    sqlx::query("DELETE FROM \"user\" WHERE id = ?")
        .bind(user.to_string())
        .execute(store.pool())
        .await
        .expect("delete test user");
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(store.pool())
        .await
        .expect("restore foreign keys");
    assert_company_access(
        &router,
        own,
        ("authorization", &bearer),
        StatusCode::UNAUTHORIZED,
        StatusCode::UNAUTHORIZED,
    )
    .await;
}

async fn viewer_role_regression(use_key: bool) {
    let (router, store, user, own, other) = company_access_fixture().await;
    // The same actor remains an operator in Alpha.
    store
        .ensure_membership(other, "user", &user.to_string(), Some("viewer"))
        .await
        .expect("viewer membership");
    let value;
    let credential = if use_key {
        value = key_fixture(&store, user, None, None, None).await;
        ("authorization", value.as_str())
    } else {
        let token = "viewer-regression-session";
        store
            .create_session(
                user,
                &sha256_hex(token),
                paperclip_domain::now() + time::Duration::hours(1),
            )
            .await
            .expect("session");
        value = format!("pc_session={token}");
        ("cookie", value.as_str())
    };
    assert_company_access(&router, own, credential, StatusCode::OK, StatusCode::OK).await;
    let (status, body) = company_request(&router, other, "PATCH", credential).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "Viewer access is read-only", "{body}");
    assert_company_access(
        &router,
        other,
        credential,
        StatusCode::OK,
        StatusCode::FORBIDDEN,
    )
    .await;
}

#[tokio::test]
async fn viewer_session_reads_but_cannot_write_in_its_viewer_company() {
    viewer_role_regression(false).await;
}

#[tokio::test]
async fn viewer_board_key_reads_but_cannot_write_in_its_viewer_company() {
    viewer_role_regression(true).await;
}

#[tokio::test]
async fn workspace_preference_write_requires_company_access_and_allows_my_viewer_settings() {
    let (router, store, user, own, other) = company_access_fixture().await;
    store
        .ensure_membership(own, "user", &user.to_string(), Some("viewer"))
        .await
        .expect("viewer membership");
    let bearer = key_fixture(&store, user, None, None, None).await;
    let mut failures = Vec::new();
    for (cid, expected) in [(own, StatusCode::OK), (other, StatusCode::NOT_FOUND)] {
        let req = json_request(
            "PUT",
            &format!("/api/companies/{cid}/workspace-preferences/me"),
            peer(36),
            &json!({ "timeZone": "Etc/UTC" }),
        );
        let (status, body, _) =
            send(router.clone(), with_header(req, "authorization", &bearer)).await;
        if status != expected {
            failures.push(format!("got {status}, expected {expected} ({body})"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn scoped_board_key_cannot_use_instance_environment_reads_without_membership() {
    let (router, store, user, _, other) = company_access_fixture().await;
    let bearer = key_fixture(&store, user, Some(other), None, None).await;
    let (status, body, _) = send(
        router,
        with_header(
            request("GET", "/api/instance/settings", peer(36)),
            "authorization",
            &bearer,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test]
async fn plugin_proxy_checks_board_key_company_before_forwarding() {
    let (router, store, user, own, other) = company_access_fixture().await;
    let key = key_fixture(&store, user, Some(other), None, None).await;
    let viewer = key_fixture(&store, user, Some(own), None, None).await;
    store
        .ensure_membership(own, "user", &user.to_string(), Some("viewer"))
        .await
        .expect("viewer membership");
    let mut failures = Vec::new();
    for (key, expected_status, expected_error) in [
        (key, StatusCode::NOT_FOUND, "resource not found"),
        (viewer, StatusCode::FORBIDDEN, "Viewer access is read-only"),
    ] {
        let req = json_request(
            "POST",
            "/api/plugins/acme.fake/api/echo",
            peer(36),
            &json!({}),
        );
        let (status, body, _) = send(router.clone(), with_header(req, "authorization", &key)).await;
        if status != expected_status || body["error"] != expected_error {
            failures.push(format!(
                "got {status} {body}, expected {expected_status} {expected_error}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn cli_challenge_company_name_respects_board_key_scope() {
    let (router, store, user, own, other) = company_access_fixture().await;
    assert!(store.claim_first_admin(user).await.expect("claim admin"));
    let restricted = key_fixture(&store, user, Some(own), None, None).await;
    let unrestricted = key_fixture(&store, user, None, None, None).await;

    let (status, body, _) = send(
        router.clone(),
        json_request(
            "POST",
            "/api/cli-auth/challenges",
            peer(38),
            &json!({ "command": "paperclip login", "requestedCompanyId": other }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let uri = format!(
        "/api/cli-auth/challenges/{}?token={}",
        body["id"].as_str().expect("challenge id"),
        body["token"].as_str().expect("challenge token")
    );
    for (key, expected_name) in [(unrestricted, json!("Beta")), (restricted, Value::Null)] {
        let (status, body, _) = send(
            router.clone(),
            with_header(request("GET", &uri, peer(38)), "authorization", &key),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["requiresSignIn"], true, "{body}");
        assert_eq!(body["canApprove"], false, "{body}");
        assert_eq!(body["requestedCompanyName"], expected_name, "{body}");
    }
}

/// Upstream `routes/companies.ts`: only the local board or an effective
/// instance administrator creates companies.
#[tokio::test]
async fn company_creation_requires_an_instance_administrator() {
    let (router, store, user, own, _) = company_access_fixture().await;
    let create = async |bearer: &str, prefix: &str| {
        let req = json_request(
            "POST",
            "/api/companies",
            peer(37),
            &json!({ "name": "New", "issuePrefix": prefix }),
        );
        send(router.clone(), with_header(req, "authorization", bearer)).await
    };
    let key = key_fixture(&store, user, None, None, None).await;
    let before = store.list_companies().await.expect("companies").len();
    let (status, body, _) = create(&key, "NEWA").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "member: {body}");

    sqlx::query("UPDATE \"user\" SET is_instance_admin = 1 WHERE id = ?")
        .bind(user.to_string())
        .execute(store.pool())
        .await
        .expect("promote");
    let restricted = key_fixture(&store, user, Some(own), None, None).await;
    let (status, body, _) = create(&restricted, "NEWB").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "restricted admin key: {body}"
    );
    assert_eq!(
        store.list_companies().await.expect("companies").len(),
        before,
        "refusals create nothing"
    );
    let (status, body, _) = create(&key, "NEWC").await;
    assert_eq!(status, StatusCode::CREATED, "administrator: {body}");
    let company_id = body["id"].as_str().unwrap().parse().unwrap();
    let membership = store
        .find_membership(company_id, "user", &user.to_string())
        .await
        .unwrap()
        .expect("creator is an active owner");
    assert_eq!(membership["membershipRole"], "owner");
    assert_eq!(membership["status"], "active");
    let responsible: String =
        sqlx::query_scalar("SELECT default_responsible_user_id FROM companies WHERE id = ?")
            .bind(company_id.to_string())
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(responsible, user.to_string());
    let grants = store
        .list_principal_grants(company_id, "user", &user.to_string())
        .await
        .unwrap();
    assert!(
        grants
            .iter()
            .any(|grant| grant["permissionKey"] == "skills:create")
    );
}

#[tokio::test]
async fn company_scoped_key_issuance_requires_an_active_company_membership() {
    let (router, store, user, _, other) = company_access_fixture().await;
    assert!(store.claim_first_admin(user).await.unwrap());
    let session = Uuid::new_v4().to_string();
    store
        .create_session(
            user,
            &sha256_hex(&session),
            paperclip_domain::now() + time::Duration::hours(1),
        )
        .await
        .unwrap();
    let cookie = format!("pc_session={session}");
    let issue_key = || {
        with_header(
            json_request(
                "POST",
                "/api/board-api-keys",
                peer(39),
                &json!({ "companyId": other }),
            ),
            "cookie",
            &cookie,
        )
    };
    let (status, _, _) = send(router.clone(), issue_key()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        store
            .list_board_keys(Some(user), None, false)
            .await
            .unwrap()
            .is_empty()
    );

    store
        .ensure_membership(other, "user", &user.to_string(), Some("operator"))
        .await
        .unwrap();
    let (status, key, _) = send(router.clone(), issue_key()).await;
    assert_eq!(status, StatusCode::CREATED);
    let bearer = format!("Bearer {}", key["token"].as_str().unwrap());
    let (status, body) = company_request(&router, other, "PATCH", ("authorization", &bearer)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}
