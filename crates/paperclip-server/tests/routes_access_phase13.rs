//! Phase 13 T4 access tests: invite onboarding manifest/text
//! builders (token-hash auth, revoked/expired 404, accepted
//! still 200) and the cli-auth device flow (create/poll/
//! approve/cancel/me, CAS consume, minted board key, loud
//! gates). All loopback oneshot against in-memory SQLite
//! created by each test; no sockets are bound, tokens are
//! fake fixtures, and each test uses its own limiter peer IP.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode};
use paperclip_db::{NewCliAuthChallenge, Store};
use paperclip_server::AppState;
use paperclip_server::auth::sha256_hex;
use paperclip_server::config::{Config, DeploymentMode};
use paperclip_server::routes_access::routes;
use serde_json::{Value, json};
use time::Duration;
use tower::ServiceExt;
use uuid::Uuid;

struct Seed {
    state: AppState,
    store: Store,
    company_id: Uuid,
    other_company_id: Uuid,
}

async fn seeded() -> Seed {
    seeded_with_vars(HashMap::new()).await
}

async fn seeded_with_vars(vars: HashMap<&str, String>) -> Seed {
    let store = Store::connect_memory().await.expect("memory store");
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let other = store
        .create_company("Beta", "BET")
        .await
        .expect("company b");
    let config = Config::from_getter(|key| vars.get(key).cloned()).expect("test config");
    let state = AppState::new(store.clone(), config);
    Seed {
        state,
        store,
        company_id: company.id,
        other_company_id: other.id,
    }
}

fn loopback(octet: u8) -> IpAddr {
    IpAddr::from([127, 0, 0, octet])
}

fn remote(octet: u8) -> IpAddr {
    IpAddr::from([198, 51, 100, octet])
}

fn base(method: &str, uri: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json")
}

fn json_req(method: &str, uri: &str, body: Value) -> Request<Body> {
    base(method, uri)
        .body(Body::from(body.to_string()))
        .expect("request body")
}

fn with_peer(mut req: Request<Body>, peer: IpAddr) -> Request<Body> {
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::new(peer, 49152)));
    req
}

fn with_session(mut req: Request<Body>, raw_token: &str) -> Request<Body> {
    req.headers_mut().insert(
        axum::http::header::COOKIE,
        format!("pc_session={raw_token}")
            .parse()
            .expect("cookie header"),
    );
    req
}

fn with_bearer(mut req: Request<Body>, raw_token: &str) -> Request<Body> {
    req.headers_mut().insert(
        axum::http::header::AUTHORIZATION,
        format!("Bearer {raw_token}").parse().expect("auth header"),
    );
    req
}

async fn send_full(
    state: AppState,
    peer: IpAddr,
    req: Request<Body>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = routes()
        .with_state(state)
        .oneshot(with_peer(req, peer))
        .await
        .expect("oneshot");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, headers, bytes.to_vec())
}

async fn send(state: AppState, peer: IpAddr, req: Request<Body>) -> (StatusCode, Value) {
    let (status, _, bytes) = send_full(state, peer, req).await;
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn make_user(store: &Store, name: &str, email: &str) -> Uuid {
    store
        .create_user(name, email, None)
        .await
        .expect("create user")
        .id
}

async fn session_for(store: &Store, user_id: Uuid) -> String {
    let raw = format!("test-session-{}", Uuid::new_v4());
    store
        .create_session(
            user_id,
            &sha256_hex(&raw),
            paperclip_domain::now() + Duration::hours(4),
        )
        .await
        .expect("create session");
    raw
}

async fn member_session(seed: &Seed, user_id: Uuid) -> String {
    seed.store
        .ensure_membership(
            seed.company_id,
            "user",
            &user_id.to_string(),
            Some("operator"),
        )
        .await
        .expect("membership");
    session_for(&seed.store, user_id).await
}

async fn create_invite_api(seed: &Seed, peer: IpAddr, body: Value) -> (StatusCode, Value) {
    let req = json_req(
        "POST",
        &format!("/api/companies/{}/invites", seed.company_id),
        body,
    );
    send(seed.state.clone(), peer, req).await
}

async fn create_challenge(seed: &Seed, peer: IpAddr, body: Value) -> (StatusCode, Value) {
    let req = json_req("POST", "/api/cli-auth/challenges", body);
    send(seed.state.clone(), peer, req).await
}

#[tokio::test]
async fn onboarding_manifest_text_and_accepted_fork() {
    let seed = seeded().await;
    assert_eq!(
        seed.state.config.deployment_mode,
        DeploymentMode::LocalTrusted
    );
    let peer = loopback(11);
    let (status, created) = create_invite_api(
        &seed,
        peer,
        json!({ "allowedJoinTypes": "both", "humanRole": "operator", "agentMessage": "welcome aboard" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str().expect("invite token").to_owned();
    let invite_id = created["id"].as_str().expect("invite id").to_owned();

    let req = base("GET", &format!("/api/invites/{token}/onboarding"))
        .body(Body::empty())
        .expect("request");
    let (status, manifest) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK, "{manifest}");
    let serialized = manifest.to_string();
    assert!(
        !serialized.contains("tokenHash"),
        "no hash leak: {serialized}"
    );
    assert_eq!(manifest["invite"]["companyName"], "Acme");
    assert_eq!(manifest["invite"]["inviteMessage"], "welcome aboard");
    assert_eq!(manifest["invite"]["humanRole"], "operator");
    assert_eq!(manifest["invite"]["invitePath"], format!("/invite/{token}"));
    assert_eq!(
        manifest["invite"]["onboardingTextPath"],
        format!("/api/invites/{token}/onboarding.txt")
    );
    assert_eq!(
        manifest["invite"]["companyLogoUrl"],
        Value::Null,
        "logo substrate absent stays null"
    );
    let onboarding = &manifest["onboarding"];
    let instructions = onboarding["instructions"].as_str().expect("instructions");
    assert!(
        instructions.starts_with("Join as an external Paperclip agent"),
        "{instructions}"
    );
    assert!(
        instructions.contains("When you receive a Paperclip assignment"),
        "external-agent guidance appended verbatim"
    );
    assert_eq!(onboarding["recommendedAdapterType"], Value::Null);
    assert_eq!(onboarding["requiredFields"]["requestType"], "agent");
    assert_eq!(
        onboarding["registrationEndpoint"]["path"],
        format!("/api/invites/{token}/accept")
    );
    assert_eq!(
        onboarding["registrationEndpoint"]["url"], onboarding["registrationEndpoint"]["path"],
        "path-only: no Host-derived absolute URL"
    );
    assert_eq!(
        onboarding["claimEndpointTemplate"]["path"],
        "/api/join-requests/{requestId}/claim-api-key"
    );
    assert_eq!(
        onboarding["skill"]["path"],
        format!("/api/invites/{token}/skills/paperclip")
    );
    assert_eq!(onboarding["skill"]["url"], onboarding["skill"]["path"]);
    assert_eq!(onboarding["textInstructions"]["contentType"], "text/plain");
    assert_eq!(
        onboarding["connectivity"]["deploymentMode"],
        "local_trusted"
    );
    assert_eq!(onboarding["connectivity"]["deploymentExposure"], "private");
    assert_eq!(onboarding["connectivity"]["bindHost"], "127.0.0.1");
    assert_eq!(
        onboarding["connectivity"]["connectionCandidates"],
        json!([]),
        "loopback bind yields no candidates"
    );
    assert_eq!(onboarding["connectivity"]["diagnostics"], json!([]));

    let req = base("GET", &format!("/api/invites/{token}/onboarding.txt"))
        .body(Body::empty())
        .expect("request");
    let (status, headers, bytes) = send_full(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/plain; charset=utf-8")
    );
    let text = String::from_utf8(bytes).expect("utf8 text");
    assert!(text.starts_with("# Paperclip Agent Onboarding"), "{text}");
    assert!(text.contains("- companyName: Acme"), "{text}");
    assert!(text.contains("## Message from inviter"), "{text}");
    assert!(text.contains("welcome aboard"), "{text}");
    assert!(
        text.contains(&format!("POST /api/invites/{token}/accept")),
        "registration endpoint path line: {text}"
    );
    assert!(
        text.contains("POST /api/join-requests/{requestId}/claim-api-key"),
        "claim template line: {text}"
    );
    assert!(
        text.contains(&format!("GET /api/invites/{token}/skills/paperclip")),
        "skill path line: {text}"
    );
    assert!(
        text.contains("When you receive a Paperclip assignment"),
        "{text}"
    );
    assert!(text.contains("## Helpful endpoints"), "{text}");
    assert!(text.ends_with('\n'), "document ends with newline");

    // Accepted fork: the token summary now 404s, onboarding
    // still answers (revoked/expired only, never accepted).
    let accepted = seed
        .store
        .accept_invite_cas(Uuid::parse_str(&invite_id).expect("invite uuid"))
        .await
        .expect("accept cas");
    assert!(accepted);
    let req = base("GET", &format!("/api/invites/{token}"))
        .body(Body::empty())
        .expect("request");
    let (status, _) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "consumed token summary 404s");
    let req = base("GET", &format!("/api/invites/{token}/onboarding"))
        .body(Body::empty())
        .expect("request");
    let (status, manifest) = send(seed.state.clone(), peer, req).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "accepted still onboards: {manifest}"
    );
}

#[tokio::test]
async fn onboarding_dead_tokens_404() {
    let seed = seeded().await;
    let peer = loopback(12);

    for suffix in ["onboarding", "onboarding.txt"] {
        let req = base(
            "GET",
            &format!("/api/invites/pcp_invite_unknown_fixture/{suffix}"),
        )
        .body(Body::empty())
        .expect("request");
        let (status, _) = send(seed.state.clone(), peer, req).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "unknown token {suffix}");
    }

    // Revoked.
    let (status, created) = create_invite_api(
        &seed,
        peer,
        json!({ "allowedJoinTypes": "both", "humanRole": "operator" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str().expect("token").to_owned();
    let invite_id = created["id"].as_str().expect("id").to_owned();
    let req = json_req(
        "POST",
        &format!("/api/invites/{invite_id}/revoke"),
        json!({}),
    );
    let (status, revoked) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK, "{revoked}");
    let req = base("GET", &format!("/api/invites/{token}/onboarding"))
        .body(Body::empty())
        .expect("request");
    let (status, _) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "revoked token");

    // Expired (direct store insert with a past expiry).
    let raw = "pcp_invite_expired_fixture";
    seed.store
        .create_invite(
            Some(seed.company_id),
            "human",
            &sha256_hex(raw),
            "both",
            None,
            paperclip_domain::now() - Duration::hours(1),
            None,
        )
        .await
        .expect("expired invite");
    for suffix in ["onboarding", "onboarding.txt"] {
        let req = base("GET", &format!("/api/invites/{raw}/{suffix}"))
            .body(Body::empty())
            .expect("request");
        let (status, _) = send(seed.state.clone(), peer, req).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "expired token {suffix}");
    }
}

#[tokio::test]
async fn onboarding_and_cli_create_rate_limits_429() {
    let seed = seeded().await;
    let peer = loopback(13);
    for attempt in 1..=20 {
        let req = base("GET", "/api/invites/pcp_invite_probe/onboarding")
            .body(Body::empty())
            .expect("request");
        let (status, _) = send(seed.state.clone(), peer, req).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "probe {attempt} under limit");
    }
    let req = base("GET", "/api/invites/pcp_invite_probe/onboarding")
        .body(Body::empty())
        .expect("request");
    let (status, body) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");

    let create_peer = loopback(14);
    for attempt in 1..=20 {
        let (status, body) =
            create_challenge(&seed, create_peer, json!({ "command": "paperclip login" })).await;
        assert_eq!(status, StatusCode::CREATED, "create {attempt}: {body}");
    }
    let (status, body) =
        create_challenge(&seed, create_peer, json!({ "command": "paperclip login" })).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
}

#[tokio::test]
async fn onboarding_config_diagnostics_and_candidates() {
    let vars: HashMap<&str, String> = [
        ("PAPERCLIP_DEPLOYMENT_MODE", "authenticated"),
        ("PAPERCLIP_SIGNING_SECRET", "test-master-key-0123456789"),
        ("PAPERCLIP_DEPLOYMENT_EXPOSURE", "private"),
        ("HOST", "127.0.0.1"),
        (
            "PAPERCLIP_ALLOWED_HOSTNAMES",
            "api.example.com,beta.example.com",
        ),
    ]
    .iter()
    .map(|(k, v)| (*k, (*v).to_owned()))
    .collect();
    let seed = seeded_with_vars(vars).await;
    assert_eq!(
        seed.state.config.deployment_mode,
        DeploymentMode::Authenticated
    );
    let peer = loopback(15);

    let raw = "pcp_invite_cfg_fixture";
    let defaults = json!({ "agentMessage": "hi" });
    seed.store
        .create_invite(
            Some(seed.company_id),
            "agent",
            &sha256_hex(raw),
            "agent",
            Some(&defaults),
            paperclip_domain::now() + Duration::hours(24),
            None,
        )
        .await
        .expect("cfg invite");

    let req = base("GET", &format!("/api/invites/{raw}/onboarding"))
        .body(Body::empty())
        .expect("request");
    let (status, manifest) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK, "{manifest}");
    let connectivity = &manifest["onboarding"]["connectivity"];
    assert_eq!(connectivity["deploymentMode"], "authenticated");
    assert_eq!(connectivity["deploymentExposure"], "private");
    assert_eq!(
        connectivity["connectionCandidates"],
        json!([
            "http://api.example.com:3100",
            "http://beta.example.com:3100"
        ])
    );
    let diagnostics = connectivity["diagnostics"].as_array().expect("diagnostics");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(
        diagnostics[0]["code"],
        "openclaw_onboarding_private_loopback_bind"
    );
    assert_eq!(diagnostics[0]["level"], "warn");
    assert!(
        diagnostics[0]["hint"]
            .as_str()
            .expect("hint")
            .contains("--bind lan"),
        "{diagnostics:?}"
    );
    assert!(
        connectivity["guidance"]
            .as_str()
            .expect("guidance")
            .contains("allowed-hostname <host>"),
        "{connectivity:?}"
    );

    let req = base("GET", &format!("/api/invites/{raw}/onboarding.txt"))
        .body(Body::empty())
        .expect("request");
    let (status, _, bytes) = send_full(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(bytes).expect("utf8");
    assert!(
        text.contains("## Suggested Paperclip base URLs to try"),
        "{text}"
    );
    assert!(text.contains("- http://api.example.com:3100"), "{text}");
    assert!(text.contains("## Connectivity diagnostics"), "{text}");
    assert!(
        text.contains("- [warn] Paperclip is bound to loopback in authenticated/private mode."),
        "{text}"
    );
}

#[tokio::test]
async fn cli_auth_lifecycle_and_minted_key() {
    let seed = seeded().await;
    let peer = loopback(16);
    let approver = make_user(&seed.store, "Approver", "approver@example.com").await;
    let approver_session = member_session(&seed, approver).await;
    let other = make_user(&seed.store, "Other", "other@example.com").await;
    let other_session = member_session(&seed, other).await;

    let (status, created) = create_challenge(
        &seed,
        peer,
        json!({
            "command": "paperclip login",
            "clientName": "Paperclip CLI",
            "requestedCompanyId": seed.company_id.to_string(),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let created_text = created.to_string();
    assert!(!created_text.contains("secretHash"), "no secret hash leak");
    assert!(
        !created_text.contains("pendingKeyHash"),
        "no pending hash leak"
    );
    let id = created["id"].as_str().expect("challenge id").to_owned();
    let token = created["token"]
        .as_str()
        .expect("challenge token")
        .to_owned();
    let board_token = created["boardApiToken"]
        .as_str()
        .expect("pending board token")
        .to_owned();
    assert!(token.starts_with("pcp_cli_auth_"), "{token}");
    assert!(board_token.starts_with("pcp_board_"), "{board_token}");
    assert_eq!(
        created["approvalPath"],
        format!("/cli-auth/{id}?token={token}")
    );
    assert_eq!(
        created["approvalUrl"],
        Value::Null,
        "path-only approval URL"
    );
    assert_eq!(created["pollPath"], format!("/cli-auth/challenges/{id}"));
    assert_eq!(created["suggestedPollIntervalMs"], 1000);

    // Poll negatives are indistinguishable 404s; bad id is 400.
    let req = base("GET", &format!("/api/cli-auth/challenges/{id}"))
        .body(Body::empty())
        .expect("request");
    let (status, _) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "missing token");
    let req = base(
        "GET",
        &format!("/api/cli-auth/challenges/{id}?token=wrong-token-123456"),
    )
    .body(Body::empty())
    .expect("request");
    let (status, _) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "wrong token");
    let req = base(
        "GET",
        &format!("/api/cli-auth/challenges/{}?token={token}", Uuid::new_v4()),
    )
    .body(Body::empty())
    .expect("request");
    let (status, _) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown id");
    let req = base(
        "GET",
        &format!("/api/cli-auth/challenges/nope?token={token}"),
    )
    .body(Body::empty())
    .expect("request");
    let (status, body) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "non-uuid id: {body}");

    // Signed-out poll enrichment.
    let req = base(
        "GET",
        &format!("/api/cli-auth/challenges/{id}?token={token}"),
    )
    .body(Body::empty())
    .expect("request");
    let (status, poll) = send(seed.state.clone(), remote(16), req).await;
    assert_eq!(status, StatusCode::OK, "{poll}");
    assert_eq!(poll["status"], "pending");
    assert_eq!(poll["requiresSignIn"], true);
    assert_eq!(poll["canApprove"], false);
    assert_eq!(poll["currentUserId"], Value::Null);
    assert_eq!(poll["requestedCompanyName"], Value::Null);
    assert_eq!(poll["approvedByUser"], Value::Null);

    // Signed-in member poll: can approve, company name visible.
    let req = with_session(
        base(
            "GET",
            &format!("/api/cli-auth/challenges/{id}?token={token}"),
        )
        .body(Body::empty())
        .expect("request"),
        &approver_session,
    );
    let (status, poll) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK, "{poll}");
    assert_eq!(poll["requiresSignIn"], false);
    assert_eq!(poll["canApprove"], true);
    assert_eq!(poll["currentUserId"], approver.to_string());
    assert_eq!(poll["requestedCompanyName"], "Acme");
    assert!(!poll.to_string().contains("secretHash"));

    // Wrong-token approve is the same 404.
    let req = with_session(
        json_req(
            "POST",
            &format!("/api/cli-auth/challenges/{id}/approve"),
            json!({ "token": "wrong-token-123456" }),
        ),
        &approver_session,
    );
    let (status, _) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "approve wrong token");

    // Approve mints the pending board key.
    let req = with_session(
        json_req(
            "POST",
            &format!("/api/cli-auth/challenges/{id}/approve"),
            json!({ "token": token }),
        ),
        &approver_session,
    );
    let (status, approved) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["approved"], true);
    assert_eq!(approved["status"], "approved");
    assert_eq!(approved["userId"], approver.to_string());
    assert_eq!(approved["agentId"], Value::Null);
    assert_eq!(approved["companyId"], seed.company_id.to_string());
    let key_id = approved["keyId"]
        .as_str()
        .expect("minted key id")
        .to_owned();

    // Poll now reports approved.
    let req = base(
        "GET",
        &format!("/api/cli-auth/challenges/{id}?token={token}"),
    )
    .body(Body::empty())
    .expect("request");
    let (status, poll) = send(seed.state.clone(), remote(17), req).await;
    assert_eq!(status, StatusCode::OK, "{poll}");
    assert_eq!(poll["status"], "approved");
    assert!(poll["approvedAt"].is_string());

    // Same-user replay is idempotent; other-user approve 409s.
    let req = with_session(
        json_req(
            "POST",
            &format!("/api/cli-auth/challenges/{id}/approve"),
            json!({ "token": token }),
        ),
        &approver_session,
    );
    let (status, replay) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["keyId"], key_id, "replay mints no second key");
    let req = with_session(
        json_req(
            "POST",
            &format!("/api/cli-auth/challenges/{id}/approve"),
            json!({ "token": token }),
        ),
        &other_session,
    );
    let (status, body) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::CONFLICT, "other-user approve: {body}");

    // The pending token from create is the minted key: it
    // authenticates as the approver's board key (house gate
    // denies BoardKey-sourced key management, so /cli-auth/me
    // is the read proof) and then revokes itself.
    let req = with_bearer(
        base("GET", "/api/cli-auth/me")
            .body(Body::empty())
            .expect("request"),
        &board_token,
    );
    let (status, me) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["source"], "board_key");
    assert_eq!(me["keyId"], key_id);
    assert_eq!(me["userId"], approver.to_string());
    let req = with_bearer(
        base("POST", "/api/cli-auth/revoke-current")
            .body(Body::empty())
            .expect("request"),
        &board_token,
    );
    let (status, revoked) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK, "revoke-current: {revoked}");
    assert_eq!(revoked["ok"], true);
    assert_eq!(revoked["keyId"], key_id);
}

#[tokio::test]
async fn cli_auth_cancel_expiry_and_gates() {
    let seed = seeded().await;
    let peer = loopback(17);
    let approver = make_user(&seed.store, "Approver", "approver2@example.com").await;
    let approver_session = member_session(&seed, approver).await;

    // Validation + deferred agent_key are loud 422s.
    for body in [
        json!({ "command": "x", "challengeKind": "agent_key", "agentName": "Bot" }),
        json!({ "command": "x", "requestedAccess": "everything" }),
        json!({ "clientName": "x" }),
        json!({ "command": "x", "surprise": true }),
        json!({ "command": "   " }),
    ] {
        let (status, resp) = create_challenge(&seed, peer, body.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body} -> {resp}");
    }

    // Cancel flow: wrong token 404, correct token cancels,
    // approve afterwards echoes cancelled.
    let (status, created) =
        create_challenge(&seed, peer, json!({ "command": "paperclip login" })).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().expect("id").to_owned();
    let token = created["token"].as_str().expect("token").to_owned();
    let req = json_req(
        "POST",
        &format!("/api/cli-auth/challenges/{id}/cancel"),
        json!({ "token": "wrong-token-123456" }),
    );
    let (status, _) = send(seed.state.clone(), remote(18), req).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "cancel wrong token");
    let req = json_req(
        "POST",
        &format!("/api/cli-auth/challenges/{id}/cancel"),
        json!({ "token": token }),
    );
    let (status, cancelled) = send(seed.state.clone(), remote(18), req).await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(cancelled["cancelled"], true);
    let req = with_session(
        json_req(
            "POST",
            &format!("/api/cli-auth/challenges/{id}/approve"),
            json!({ "token": token }),
        ),
        &approver_session,
    );
    let (status, echo) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK, "{echo}");
    assert_eq!(echo["approved"], false);
    assert_eq!(echo["status"], "cancelled");

    // Cancelling an approved challenge echoes approved.
    let (status, created) =
        create_challenge(&seed, peer, json!({ "command": "paperclip login" })).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id2 = created["id"].as_str().expect("id2").to_owned();
    let token2 = created["token"].as_str().expect("token2").to_owned();
    let req = with_session(
        json_req(
            "POST",
            &format!("/api/cli-auth/challenges/{id2}/approve"),
            json!({ "token": token2 }),
        ),
        &approver_session,
    );
    let (status, approved) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    let req = json_req(
        "POST",
        &format!("/api/cli-auth/challenges/{id2}/cancel"),
        json!({ "token": token2 }),
    );
    let (status, echo) = send(seed.state.clone(), remote(19), req).await;
    assert_eq!(status, StatusCode::OK, "{echo}");
    assert_eq!(echo["status"], "approved");
    assert_eq!(echo["cancelled"], false);

    // Expired challenge (store-inserted past its TTL): poll
    // and approve both report expired, nothing mints.
    let raw_secret = "pcp_cli_auth_expired_fixture_token";
    let expired_row = seed
        .store
        .create_cli_auth_challenge(NewCliAuthChallenge {
            secret_hash: sha256_hex(raw_secret),
            command: "paperclip login".to_owned(),
            client_name: None,
            requested_access: "board".to_owned(),
            challenge_kind: "board".to_owned(),
            requested_agent_name: None,
            requested_agent_role: None,
            requested_company_id: None,
            pending_key_hash: sha256_hex("pcp_board_expired_fixture"),
            pending_key_name: "fixture (board)".to_owned(),
            expires_at: paperclip_domain::now() - Duration::minutes(1),
        })
        .await
        .expect("expired challenge");
    let expired_id = expired_row["id"].as_str().expect("expired id").to_owned();
    let req = base(
        "GET",
        &format!("/api/cli-auth/challenges/{expired_id}?token={raw_secret}"),
    )
    .body(Body::empty())
    .expect("request");
    let (status, poll) = send(seed.state.clone(), remote(20), req).await;
    assert_eq!(status, StatusCode::OK, "{poll}");
    assert_eq!(poll["status"], "expired");
    let req = with_session(
        json_req(
            "POST",
            &format!("/api/cli-auth/challenges/{expired_id}/approve"),
            json!({ "token": raw_secret }),
        ),
        &approver_session,
    );
    let (status, echo) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK, "{echo}");
    assert_eq!(echo["approved"], false);
    assert_eq!(echo["status"], "expired");
    assert_eq!(echo["keyId"], Value::Null);

    // BoardKey-source approve is 403.
    let req = with_session(
        json_req("POST", "/api/board-api-keys", json!({ "name": "gate key" })),
        &approver_session,
    );
    let (status, key_created) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::CREATED, "{key_created}");
    let gate_key = key_created["token"]
        .as_str()
        .expect("gate key token")
        .to_owned();
    let (status, created) =
        create_challenge(&seed, peer, json!({ "command": "paperclip login" })).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id3 = created["id"].as_str().expect("id3").to_owned();
    let token3 = created["token"].as_str().expect("token3").to_owned();
    let req = with_bearer(
        json_req(
            "POST",
            &format!("/api/cli-auth/challenges/{id3}/approve"),
            json!({ "token": token3 }),
        ),
        &gate_key,
    );
    let (status, body) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "board-key approve: {body}");

    // Wrong-company approve is 403; poll hides the company.
    let (status, created) = create_challenge(
        &seed,
        peer,
        json!({
            "command": "paperclip login",
            "requestedCompanyId": seed.other_company_id.to_string(),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id4 = created["id"].as_str().expect("id4").to_owned();
    let token4 = created["token"].as_str().expect("token4").to_owned();
    let req = with_session(
        base(
            "GET",
            &format!("/api/cli-auth/challenges/{id4}?token={token4}"),
        )
        .body(Body::empty())
        .expect("request"),
        &approver_session,
    );
    let (status, poll) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK, "{poll}");
    assert_eq!(poll["canApprove"], false);
    assert_eq!(poll["requestedCompanyName"], Value::Null);
    let req = with_session(
        json_req(
            "POST",
            &format!("/api/cli-auth/challenges/{id4}/approve"),
            json!({ "token": token4 }),
        ),
        &approver_session,
    );
    let (status, body) = send(seed.state.clone(), peer, req).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "wrong-company approve: {body}"
    );

    // instance_admin_required: member 403, admin 200.
    let (status, created) = create_challenge(
        &seed,
        peer,
        json!({
            "command": "paperclip login",
            "requestedAccess": "instance_admin_required",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id5 = created["id"].as_str().expect("id5").to_owned();
    let token5 = created["token"].as_str().expect("token5").to_owned();
    let req = with_session(
        json_req(
            "POST",
            &format!("/api/cli-auth/challenges/{id5}/approve"),
            json!({ "token": token5 }),
        ),
        &approver_session,
    );
    let (status, body) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "non-admin approve: {body}");
    let admin = make_user(&seed.store, "Admin", "admin@example.com").await;
    seed.store
        .set_user_instance_admin(admin, true)
        .await
        .expect("promote admin");
    let admin_session = session_for(&seed.store, admin).await;
    let req = with_session(
        json_req(
            "POST",
            &format!("/api/cli-auth/challenges/{id5}/approve"),
            json!({ "token": token5 }),
        ),
        &admin_session,
    );
    let (status, approved) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK, "admin approve: {approved}");
    assert_eq!(approved["approved"], true);
    assert_eq!(approved["companyId"], Value::Null);
    let board_token = created["boardApiToken"]
        .as_str()
        .expect("preissued board token");
    let req = with_bearer(
        json_req("PATCH", "/api/instance/settings", json!({})),
        board_token,
    );
    let response = paperclip_server::routes_environments::routes()
        .with_state(seed.state.clone())
        .oneshot(with_peer(req, peer))
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "issued key can administer the instance"
    );

    // The CLI includes a default-company hint even for an instance-admin key.
    let (status, with_hint) = create_challenge(
        &seed,
        peer,
        json!({
            "command": "paperclip login",
            "requestedAccess": "instance_admin_required",
            "requestedCompanyId": seed.company_id,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let hint_id = with_hint["id"].as_str().unwrap();
    let hint_token = with_hint["token"].as_str().unwrap();
    let approve_path = format!("/api/cli-auth/challenges/{hint_id}/approve");
    let req = with_session(
        json_req("POST", &approve_path, json!({ "token": hint_token })),
        &approver_session,
    );
    let (status, body) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "non-admin approve: {body}");
    let req = with_session(
        base(
            "GET",
            &format!("/api/cli-auth/challenges/{hint_id}?token={hint_token}"),
        )
        .body(Body::empty())
        .unwrap(),
        &admin_session,
    );
    let (status, poll) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(poll["canApprove"], true, "admin poll: {poll}");
    assert_eq!(poll["requestedCompanyId"], json!(seed.company_id));
    let req = with_session(
        json_req("POST", &approve_path, json!({ "token": hint_token })),
        &admin_session,
    );
    let (status, body) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK, "admin approve: {body}");
    assert_eq!(body["approved"], true);
    let raw = with_hint["boardApiToken"].as_str().expect("board token");
    let key = seed
        .store
        .get_board_key_by_hash(&sha256_hex(raw))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(key.company_id, None);
    let request = with_bearer(json_req("PATCH", "/api/instance/settings", json!({})), raw);
    let response = paperclip_server::routes_environments::routes()
        .with_state(seed.state.clone())
        .oneshot(with_peer(request, peer))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // Unauthenticated approve (non-loopback peer) is 401; the
    // loopback implicit board has no DB user to own a key (403).
    let (status, created) =
        create_challenge(&seed, peer, json!({ "command": "paperclip login" })).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id6 = created["id"].as_str().expect("id6").to_owned();
    let token6 = created["token"].as_str().expect("token6").to_owned();
    let req = json_req(
        "POST",
        &format!("/api/cli-auth/challenges/{id6}/approve"),
        json!({ "token": token6 }),
    );
    let (status, body) = send(seed.state.clone(), remote(21), req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "anon approve: {body}");
    let req = json_req(
        "POST",
        &format!("/api/cli-auth/challenges/{id6}/approve"),
        json!({ "token": token6 }),
    );
    let (status, body) = send(seed.state.clone(), loopback(21), req).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "local-implicit approve: {body}"
    );
}

#[tokio::test]
async fn cli_auth_me_matrix() {
    let seed = seeded().await;
    let peer = loopback(18);
    let user = make_user(&seed.store, "Me User", "me@example.com").await;
    let session = member_session(&seed, user).await;
    seed.store
        .ensure_membership(
            seed.other_company_id,
            "user",
            &user.to_string(),
            Some("operator"),
        )
        .await
        .expect("second membership");

    // Anonymous (non-loopback) and local-implicit both 401:
    // /cli-auth/me requires a real board user.
    let req = base("GET", "/api/cli-auth/me")
        .body(Body::empty())
        .expect("request");
    let (status, _) = send(seed.state.clone(), remote(22), req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "anon me");
    let req = base("GET", "/api/cli-auth/me")
        .body(Body::empty())
        .expect("request");
    let (status, _) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "local-implicit me");

    // Session snapshot over both memberships.
    let req = with_session(
        base("GET", "/api/cli-auth/me")
            .body(Body::empty())
            .expect("request"),
        &session,
    );
    let (status, me) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["userId"], user.to_string());
    assert_eq!(me["user"]["email"], "me@example.com");
    assert_eq!(me["user"]["name"], "Me User");
    assert_eq!(me["isInstanceAdmin"], false);
    assert_eq!(me["source"], "session");
    assert_eq!(me["keyId"], Value::Null);
    let mut company_ids: Vec<String> = me["companyIds"]
        .as_array()
        .expect("companyIds")
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    company_ids.sort();
    let mut expected = vec![
        seed.company_id.to_string(),
        seed.other_company_id.to_string(),
    ];
    expected.sort();
    assert_eq!(company_ids, expected);
    let membership_companies: Vec<String> = me["memberships"]
        .as_array()
        .expect("memberships")
        .iter()
        .filter_map(|row| {
            row.get("companyId")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(membership_companies.len(), 2, "{membership_companies:?}");

    // Instance-admin session reads the flag from the user row.
    let admin = make_user(&seed.store, "Admin", "admin2@example.com").await;
    seed.store
        .set_user_instance_admin(admin, true)
        .await
        .expect("promote");
    let admin_session = session_for(&seed.store, admin).await;
    let req = with_session(
        base("GET", "/api/cli-auth/me")
            .body(Body::empty())
            .expect("request"),
        &admin_session,
    );
    let (status, me) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["isInstanceAdmin"], true);

    // Company-scoped board key narrows to its scope.
    let req = with_session(
        json_req(
            "POST",
            "/api/board-api-keys",
            json!({ "name": "scoped", "companyId": seed.company_id.to_string() }),
        ),
        &session,
    );
    let (status, key_created) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::CREATED, "{key_created}");
    let scoped_id = key_created["id"]
        .as_str()
        .expect("scoped key id")
        .to_owned();
    let scoped_token = key_created["token"]
        .as_str()
        .expect("scoped token")
        .to_owned();
    let req = with_bearer(
        base("GET", "/api/cli-auth/me")
            .body(Body::empty())
            .expect("request"),
        &scoped_token,
    );
    let (status, me) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["source"], "board_key");
    assert_eq!(me["keyId"], scoped_id);
    assert_eq!(me["isInstanceAdmin"], false);
    assert_eq!(me["companyIds"], json!([seed.company_id.to_string()]));
    let memberships = me["memberships"].as_array().expect("memberships");
    assert!(!memberships.is_empty(), "scoped memberships kept: {me}");
    assert!(
        memberships
            .iter()
            .all(|row| row["companyId"] == seed.company_id.to_string()),
        "memberships filtered to scope: {me}"
    );

    // Unrestricted board key keeps the full snapshot.
    let req = with_session(
        json_req("POST", "/api/board-api-keys", json!({ "name": "plain" })),
        &session,
    );
    let (status, key_created) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::CREATED, "{key_created}");
    let plain_id = key_created["id"].as_str().expect("plain key id").to_owned();
    let plain_token = key_created["token"]
        .as_str()
        .expect("plain token")
        .to_owned();
    let req = with_bearer(
        base("GET", "/api/cli-auth/me")
            .body(Body::empty())
            .expect("request"),
        &plain_token,
    );
    let (status, me) = send(seed.state.clone(), peer, req).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["keyId"], plain_id);
    assert_eq!(me["source"], "board_key");
    let mut key_company_ids: Vec<String> = me["companyIds"]
        .as_array()
        .expect("companyIds")
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    key_company_ids.sort();
    assert_eq!(key_company_ids, expected, "unrestricted key un-narrowed");
}
