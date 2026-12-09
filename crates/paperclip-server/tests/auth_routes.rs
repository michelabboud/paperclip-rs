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
use paperclip_server::{AppState, routes_auth, routes_core};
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
        .merge(routes_core::routes())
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
