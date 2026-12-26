//! Access routes tests (Phase 12 S2 Tier A) covering invite
//! lifecycle and token gates, human and agent accept flows,
//! claim-secret negatives, role and grant clamps, member
//! protections, admin users, company access, board keys.
//! All loopback oneshot against in-memory SQLite created by
//! each test; no sockets are bound, no external delivery.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use paperclip_db::{NewIssue, Store};
use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
use paperclip_server::AppState;
use paperclip_server::auth::{hash_agent_key, sha256_hex};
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
    ceo_id: Uuid,
    engineer_id: Uuid,
}

async fn seeded() -> Seed {
    let store = Store::connect_memory().await.expect("memory store");
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let ceo = store
        .create_agent(
            company.id,
            "Chief",
            AgentRole::Ceo,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            None,
            false,
        )
        .await
        .expect("ceo");
    let engineer = store
        .create_agent(
            company.id,
            "Echo",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            None,
            false,
        )
        .await
        .expect("engineer");
    let vars: HashMap<&str, String> = HashMap::new();
    let config = Config::from_getter(|key| vars.get(key).cloned()).expect("test config");
    assert_eq!(config.deployment_mode, DeploymentMode::LocalTrusted);
    let state = AppState::new(store.clone(), config);
    Seed {
        state,
        store,
        company_id: company.id,
        ceo_id: ceo.id,
        engineer_id: engineer.id,
    }
}

fn router(state: AppState) -> axum::Router {
    routes().with_state(state)
}

fn request(method: &str, uri: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json")
}

fn with_peer(mut req: Request<Body>) -> Request<Body> {
    req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
        IpAddr::from([127, 0, 0, 1]),
        49152,
    )));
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

async fn send_raw(router: axum::Router, req: Request<Body>) -> (StatusCode, Vec<u8>) {
    let response = router.oneshot(with_peer(req)).await.expect("oneshot");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, bytes.to_vec())
}

async fn send(router: axum::Router, req: Request<Body>) -> (StatusCode, Value) {
    let (status, bytes) = send_raw(router, req).await;
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn send_json(
    router: axum::Router,
    method: &str,
    uri: &str,
    body: Value,
) -> (StatusCode, Value) {
    let req = request(method, uri)
        .body(Body::from(body.to_string()))
        .expect("request body");
    send(router, req).await
}

async fn make_user(store: &Store, name: &str, email: &str) -> paperclip_db::User {
    store
        .create_user(name, email, None)
        .await
        .expect("create user")
}

/// Mint a browser session directly in the store; returns the
/// raw cookie token.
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

async fn session_json(
    state: AppState,
    raw_token: &str,
    method: &str,
    uri: &str,
    body: Value,
) -> (StatusCode, Value) {
    let req = with_session(
        request(method, uri)
            .body(Body::from(body.to_string()))
            .expect("request body"),
        raw_token,
    );
    send(router(state), req).await
}

async fn create_invite_via_api(seed: &Seed, body: Value) -> (StatusCode, Value) {
    send_json(
        router(seed.state.clone()),
        "POST",
        &format!("/api/companies/{}/invites", seed.company_id),
        body,
    )
    .await
}

#[tokio::test]
async fn invite_lifecycle_and_token_gates() {
    let seed = seeded().await;
    let (status, created) = create_invite_via_api(
        &seed,
        json!({ "allowedJoinTypes": "both", "humanRole": "operator", "agentMessage": "welcome" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str().expect("token once").to_owned();
    assert!(token.starts_with("pcp_invite_"), "{token}");
    assert!(created.get("tokenHash").is_none(), "hash never serialized");
    assert!(
        created.get("inviteUrl").is_none(),
        "no client-host URL built"
    );
    assert_eq!(created["invitePath"], format!("/invite/{token}"));
    assert_eq!(created["humanRole"], "operator");
    let invite_id = created["id"].as_str().expect("invite id").to_owned();

    // Public token lookup without any actor.
    let (status, summary) = send(
        router(seed.state.clone()),
        request("GET", &format!("/api/invites/{token}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{summary}");
    assert_eq!(summary["companyName"], "Acme");
    assert_eq!(summary["inviteMessage"], "welcome");
    assert!(summary.get("tokenHash").is_none());

    // Unknown token answers the same 404 envelope.
    let (status, _) = send(
        router(seed.state.clone()),
        request("GET", "/api/invites/pcp_invite_nope")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // List: state computed, still no hash or token.
    let (status, list) = send(
        router(seed.state.clone()),
        request(
            "GET",
            &format!("/api/companies/{}/invites", seed.company_id),
        )
        .body(Body::empty())
        .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list.as_array().expect("array").len(), 1);
    assert_eq!(list[0]["state"], "active");
    assert!(list[0].get("tokenHash").is_none());
    assert!(list[0].get("token").is_none());

    // Revoke, then every token sub-route refuses.
    let (status, revoked) = send(
        router(seed.state.clone()),
        request("POST", &format!("/api/invites/{invite_id}/revoke"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{revoked}");
    assert_eq!(revoked["state"], "revoked");

    let (status, _) = send(
        router(seed.state.clone()),
        request("GET", &format!("/api/invites/{token}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = send_json(
        router(seed.state.clone()),
        "POST",
        &format!("/api/invites/{token}/accept"),
        json!({ "requestType": "human" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Revoke is idempotent for an already-revoked invite.
    let (status, again) = send(
        router(seed.state.clone()),
        request("POST", &format!("/api/invites/{invite_id}/revoke"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["state"], "revoked");
}

#[tokio::test]
async fn human_accept_creates_membership_and_grants() {
    let seed = seeded().await;
    let user = make_user(&seed.store, "Uma", "uma@example.com").await;
    let raw_session = session_for(&seed.store, user.id).await;

    let (status, created) = create_invite_via_api(
        &seed,
        json!({ "allowedJoinTypes": "human", "humanRole": "operator" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str().expect("token").to_owned();

    // Agent actors cannot accept human invites.
    let agent_raw = "engineer-key-for-test";
    seed.store
        .insert_agent_key(
            seed.engineer_id,
            seed.company_id,
            "test",
            &hash_agent_key(agent_raw),
            "user-1",
        )
        .await
        .expect("agent key");
    let req = with_bearer(
        request("POST", &format!("/api/invites/{token}/accept"))
            .body(Body::from(json!({ "requestType": "human" }).to_string()))
            .expect("request"),
        agent_raw,
    );
    let (status, _) = send(router(seed.state.clone()), req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Session human accept auto-approves with role grants.
    let (status, accepted) = session_json(
        seed.state.clone(),
        &raw_session,
        "POST",
        &format!("/api/invites/{token}/accept"),
        json!({ "requestType": "human" }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    assert_eq!(accepted["status"], "approved");
    assert_eq!(accepted["requestingUserId"], user.id.to_string());
    assert!(
        accepted.get("claimSecretHash").is_none(),
        "hash never serialized"
    );

    let membership = seed
        .store
        .find_membership(seed.company_id, "user", &user.id.to_string())
        .await
        .expect("find membership")
        .expect("membership created");
    assert_eq!(membership["status"], "active");
    assert_eq!(membership["membershipRole"], "operator");
    let grants = seed
        .store
        .list_principal_grants(seed.company_id, "user", &user.id.to_string())
        .await
        .expect("grants");
    assert!(
        grants
            .iter()
            .any(|g| g["permissionKey"] == "users:invite" && g["scope"].is_null()),
        "{grants:?}"
    );

    // Idempotent replay for the same accepter.
    let (status, replay) = session_json(
        seed.state.clone(),
        &raw_session,
        "POST",
        &format!("/api/invites/{token}/accept"),
        json!({ "requestType": "human" }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
    assert_eq!(replay["id"], accepted["id"]);

    // Consumed token no longer resolves publicly.
    let (status, _) = send(
        router(seed.state.clone()),
        request("GET", &format!("/api/invites/{token}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn role_clamp_admin_cannot_grant_equal_or_above() {
    let seed = seeded().await;
    let admin = make_user(&seed.store, "Ada", "ada@example.com").await;
    seed.store
        .ensure_membership(
            seed.company_id,
            "user",
            &admin.id.to_string(),
            Some("admin"),
        )
        .await
        .expect("admin membership");
    // Explicit manage-permissions row so the member patches
    // below pass the gate; clamp still compares held keys.
    seed.store
        .set_principal_grants(
            seed.company_id,
            "user",
            &admin.id.to_string(),
            &[("users:manage_permissions".to_owned(), None)],
            None,
        )
        .await
        .expect("explicit grant");
    let raw = session_for(&seed.store, admin.id).await;

    // Equal-rank invite is clamped even though upstream would
    // allow it (admin holds joins:approve by role default).
    let (status, body) = session_json(
        seed.state.clone(),
        &raw,
        "POST",
        &format!("/api/companies/{}/invites", seed.company_id),
        json!({ "humanRole": "admin" }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Below-rank invite passes.
    let (status, body) = session_json(
        seed.state.clone(),
        &raw,
        "POST",
        &format!("/api/companies/{}/invites", seed.company_id),
        json!({ "humanRole": "viewer" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // Member grant clamp: held keys pass, unheld deny, scoped deny.
    let target = make_user(&seed.store, "Omar", "omar@example.com").await;
    let membership = seed
        .store
        .ensure_membership(
            seed.company_id,
            "user",
            &target.id.to_string(),
            Some("operator"),
        )
        .await
        .expect("operator membership");
    let member_id = membership["id"].as_str().expect("member id").to_owned();
    let uri = format!(
        "/api/companies/{}/members/{member_id}/permissions",
        seed.company_id
    );

    let (status, body) = session_json(
        seed.state.clone(),
        &raw,
        "PATCH",
        &uri,
        json!({ "grants": [{ "permissionKey": "users:manage_permissions", "scope": null }] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = session_json(
        seed.state.clone(),
        &raw,
        "PATCH",
        &uri,
        json!({ "grants": [{ "permissionKey": "agents:read", "scope": null }] }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, body) = session_json(
        seed.state.clone(),
        &raw,
        "PATCH",
        &uri,
        json!({ "grants": [{ "permissionKey": "tools:use", "scope": { "x": 1 } }] }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, body) = session_json(
        seed.state.clone(),
        &raw,
        "PATCH",
        &uri,
        json!({ "grants": [{ "permissionKey": "nope:nope", "scope": null }] }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

#[tokio::test]
async fn agent_join_approve_and_claim_flow() {
    let seed = seeded().await;
    let (status, created) =
        create_invite_via_api(&seed, json!({ "allowedJoinTypes": "agent" })).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str().expect("token").to_owned();

    let (status, joined) = send_json(
        router(seed.state.clone()),
        "POST",
        &format!("/api/invites/{token}/accept"),
        json!({ "requestType": "agent", "agentName": "Rob" }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{joined}");
    assert_eq!(joined["status"], "pending_approval");
    assert!(
        joined.get("claimSecret").is_none(),
        "secret minted at approval"
    );
    assert!(joined.get("claimSecretHash").is_none());
    let join_id = joined["id"].as_str().expect("join id").to_owned();

    // A pending request exposes no state before the secret is proved.
    let (status, body) = send_json(
        router(seed.state.clone()),
        "POST",
        &format!("/api/join-requests/{join_id}/claim-api-key"),
        json!({ "claimSecret": "pcp_claim_whatever_0123456789" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "Join request not found");

    let (status, approved) = send_json(
        router(seed.state.clone()),
        "POST",
        &format!(
            "/api/companies/{}/join-requests/{join_id}/approve",
            seed.company_id
        ),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["status"], "approved");
    let claim_secret = approved["claimSecret"]
        .as_str()
        .expect("claim secret at approval")
        .to_owned();
    let agent_id = approved["createdAgentId"]
        .as_str()
        .expect("created agent")
        .to_owned();
    assert!(approved.get("claimSecretHash").is_none());

    let agent = seed
        .store
        .get_agent(Uuid::parse_str(&agent_id).expect("agent uuid"))
        .await
        .expect("created agent loads");
    assert_eq!(agent.name, "Rob");
    assert_eq!(agent.reports_to, Some(seed.ceo_id));

    // An unverified secret gets the same response as a missing request.
    let (status, body) = send_json(
        router(seed.state.clone()),
        "POST",
        &format!("/api/join-requests/{join_id}/claim-api-key"),
        json!({ "claimSecret": "pcp_claim_wrong_wrong_wrong_0123" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "Join request not found");

    let (status, claimed) = send_json(
        router(seed.state.clone()),
        "POST",
        &format!("/api/join-requests/{join_id}/claim-api-key"),
        json!({ "claimSecret": claim_secret }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{claimed}");
    let raw_key = claimed["token"]
        .as_str()
        .expect("agent key once")
        .to_owned();
    assert!(raw_key.starts_with("pc_"), "{raw_key}");
    use_claimed_agent_key(&seed, &claimed, "local-board").await;
    let keys = seed
        .store
        .list_agent_keys(Uuid::parse_str(&agent_id).expect("agent uuid"))
        .await
        .expect("agent keys");
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0]["name"], "initial-join-key");

    // Replay of the same claim secret refuses (consumed CAS).
    let (status, body) = send_json(
        router(seed.state.clone()),
        "POST",
        &format!("/api/join-requests/{join_id}/claim-api-key"),
        json!({ "claimSecret": approved["claimSecret"] }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Re-approve and reject-after-approve both refuse.
    let (status, _) = send_json(
        router(seed.state.clone()),
        "POST",
        &format!(
            "/api/companies/{}/join-requests/{join_id}/approve",
            seed.company_id
        ),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = send_json(
        router(seed.state.clone()),
        "POST",
        &format!(
            "/api/companies/{}/join-requests/{join_id}/reject",
            seed.company_id
        ),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn member_protections_patch_and_archive_reassignment() {
    let seed = seeded().await;
    let owner = make_user(&seed.store, "Ora", "ora@example.com").await;
    let admin = make_user(&seed.store, "Ada", "ada@example.com").await;
    let operator = make_user(&seed.store, "Omar", "omar@example.com").await;
    for (user, role) in [
        (&owner, "owner"),
        (&admin, "admin"),
        (&operator, "operator"),
    ] {
        seed.store
            .ensure_membership(seed.company_id, "user", &user.id.to_string(), Some(role))
            .await
            .expect("membership");
    }
    let operator_member = seed
        .store
        .find_membership(seed.company_id, "user", &operator.id.to_string())
        .await
        .expect("find")
        .expect("row");
    let operator_member_id = operator_member["id"]
        .as_str()
        .expect("member id")
        .to_owned();

    // Removal verdicts in the list view (LocalImplicit = owner).
    let (status, list) = send(
        router(seed.state.clone()),
        request(
            "GET",
            &format!("/api/companies/{}/members", seed.company_id),
        )
        .body(Body::empty())
        .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["access"]["currentUserRole"], "owner");
    let members = list["members"].as_array().expect("members");
    let by_principal = |pid: &str| {
        members
            .iter()
            .find(|m| m["principalId"] == pid)
            .unwrap_or_else(|| panic!("member {pid} present"))
    };
    assert_eq!(
        by_principal(&owner.id.to_string())["removal"]["canArchive"],
        false
    );
    assert_eq!(
        by_principal(&admin.id.to_string())["removal"]["canArchive"],
        false
    );
    assert_eq!(
        by_principal(&operator.id.to_string())["removal"]["canArchive"],
        true
    );
    assert_eq!(
        by_principal(&operator.id.to_string())["user"]["email"],
        "omar@example.com"
    );

    // Directory lists active human members only.
    let (status, dir) = send(
        router(seed.state.clone()),
        request(
            "GET",
            &format!("/api/companies/{}/user-directory", seed.company_id),
        )
        .body(Body::empty())
        .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{dir}");
    assert_eq!(dir["users"].as_array().expect("users").len(), 3);

    // Status patch on the operator member.
    let (status, patched) = send_json(
        router(seed.state.clone()),
        "PATCH",
        &format!(
            "/api/companies/{}/members/{operator_member_id}",
            seed.company_id
        ),
        json!({ "status": "suspended" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["status"], "suspended");

    // Issue assigned to the operator user, then archive with
    // reassignment to the engineer agent.
    let issue = seed
        .store
        .create_issue(
            seed.company_id,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: "Hand off".to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: None,
                assignee_user_id: Some(operator.id.to_string()),
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("issue");
    let (status, archived) = send_json(
        router(seed.state.clone()),
        "POST",
        &format!(
            "/api/companies/{}/members/{operator_member_id}/archive",
            seed.company_id
        ),
        json!({ "reassignment": { "assigneeAgentId": seed.engineer_id.to_string() } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{archived}");
    assert_eq!(archived["member"]["status"], "archived");
    assert_eq!(archived["reassignedIssueCount"], 1);
    let moved = seed.store.get_issue(issue.id).await.expect("issue loads");
    assert_eq!(moved.assignee_agent_id, Some(seed.engineer_id));
    assert_eq!(moved.assignee_user_id, None);

    // Archived members leave the default list.
    let (status, list2) = send(
        router(seed.state.clone()),
        request(
            "GET",
            &format!("/api/companies/{}/members", seed.company_id),
        )
        .body(Body::empty())
        .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list2["members"].as_array().expect("members").len(), 2);

    // Both reassignment targets at once is a validation error
    // (checked before the archived member can be re-archived:
    // use the admin member with a dual target instead).
    let admin_member = seed
        .store
        .find_membership(seed.company_id, "user", &admin.id.to_string())
        .await
        .expect("find")
        .expect("row");
    let admin_member_id = admin_member["id"].as_str().expect("member id").to_owned();
    let (status, body) = send_json(
        router(seed.state.clone()),
        "POST",
        &format!("/api/companies/{}/members/{admin_member_id}/archive", seed.company_id),
        json!({ "reassignment": { "assigneeAgentId": seed.engineer_id.to_string(), "assigneeUserId": owner.id.to_string() } }),
    )
    .await;
    // Owner-rank actor still cannot archive an admin (protected),
    // so the protection fires first; either way it must refuse.
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test]
async fn admin_users_promote_demote_and_company_access() {
    let seed = seeded().await;
    let second_company = seed
        .store
        .create_company("Beta", "BET")
        .await
        .expect("second company");
    let user = make_user(&seed.store, "Uma", "uma@example.com").await;
    seed.store
        .ensure_membership(
            seed.company_id,
            "user",
            &user.id.to_string(),
            Some("operator"),
        )
        .await
        .expect("membership");

    let (status, promoted) = send_json(
        router(seed.state.clone()),
        "POST",
        &format!("/api/admin/users/{}/promote-instance-admin", user.id),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{promoted}");
    assert_eq!(promoted["isInstanceAdmin"], true);

    let (status, users) = send(
        router(seed.state.clone()),
        request("GET", "/api/admin/users?query=uma")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{users}");
    assert_eq!(users.as_array().expect("users").len(), 1);
    assert_eq!(users[0]["activeCompanyMembershipCount"], 1);

    // Grant second company, then removal refuses while the
    // user is an instance admin (upstream protection).
    let (status, access) = send_json(
        router(seed.state.clone()),
        "PUT",
        &format!("/api/admin/users/{}/company-access", user.id),
        json!({ "companyIds": [seed.company_id.to_string(), second_company.id.to_string()] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{access}");
    assert_eq!(access["companyAccess"].as_array().expect("access").len(), 2);

    let (status, body) = send_json(
        router(seed.state.clone()),
        "PUT",
        &format!("/api/admin/users/{}/company-access", user.id),
        json!({ "companyIds": [second_company.id.to_string()] }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let (status, demoted) = send_json(
        router(seed.state.clone()),
        "POST",
        &format!("/api/admin/users/{}/demote-instance-admin", user.id),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{demoted}");
    assert_eq!(demoted["isInstanceAdmin"], false);

    let (status, _) = send_json(
        router(seed.state.clone()),
        "POST",
        &format!("/api/admin/users/{}/demote-instance-admin", user.id),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, access) = send_json(
        router(seed.state.clone()),
        "PUT",
        &format!("/api/admin/users/{}/company-access", user.id),
        json!({ "companyIds": [second_company.id.to_string()] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{access}");
    assert_eq!(access["companyAccess"].as_array().expect("access").len(), 1);
    assert_eq!(access["companyAccess"][0]["companyName"], "Beta");
}

#[tokio::test]
async fn board_keys_lifecycle_and_manager_gate() {
    let seed = seeded().await;
    let user = make_user(&seed.store, "Uma", "uma@example.com").await;
    let raw = session_for(&seed.store, user.id).await;

    let (status, created) = session_json(
        seed.state.clone(),
        &raw,
        "POST",
        "/api/board-api-keys",
        json!({ "name": "cli", "scopes": ["write"] }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str().expect("token once").to_owned();
    assert!(token.starts_with("pcp_board_"), "{token}");
    assert!(created.get("keyHash").is_none());
    assert_eq!(created["scopes"], json!(["write"]));
    let key_id = created["id"].as_str().expect("key id").to_owned();

    let (status, list) = session_json(
        seed.state.clone(),
        &raw,
        "GET",
        "/api/board-api-keys",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list.as_array().expect("keys").len(), 1);
    assert!(list[0].get("token").is_none());

    // BoardKey-sourced actors cannot manage keys (bounded).
    let req = with_bearer(
        request("POST", "/api/board-api-keys")
            .body(Body::from(json!({ "name": "child" }).to_string()))
            .expect("request"),
        &token,
    );
    let (status, _) = send(router(seed.state.clone()), req).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Bad scope token refuses.
    let (status, _) = session_json(
        seed.state.clone(),
        &raw,
        "POST",
        "/api/board-api-keys",
        json!({ "scopes": ["bogus"] }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // revoke-current: session actors refuse (422); the board-key
    // actor revokes exactly its own key via hash resolution.
    let (status, _) = session_json(
        seed.state.clone(),
        &raw,
        "POST",
        "/api/cli-auth/revoke-current",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let req = with_bearer(
        request("POST", "/api/cli-auth/revoke-current")
            .body(Body::empty())
            .expect("request"),
        &token,
    );
    let (status, body) = send(router(seed.state.clone()), req).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["keyId"], key_id);
    // The revoked key no longer resolves as an actor.
    let req = with_bearer(
        request("GET", "/api/board-api-keys")
            .body(Body::empty())
            .expect("request"),
        &token,
    );
    let (status, _) = send(router(seed.state.clone()), req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, deleted) = session_json(
        seed.state.clone(),
        &raw,
        "DELETE",
        &format!("/api/board-api-keys/{key_id}"),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["ok"], true);

    let (status, list) = session_json(
        seed.state.clone(),
        &raw,
        "GET",
        "/api/board-api-keys",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list.as_array().expect("keys").len(), 0);

    let (status, list) = session_json(
        seed.state.clone(),
        &raw,
        "GET",
        "/api/board-api-keys?includeInactive=true",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list.as_array().expect("keys").len(), 1);

    let (status, _) = session_json(
        seed.state.clone(),
        &raw,
        "DELETE",
        &format!("/api/board-api-keys/{key_id}"),
        json!({}),
    )
    .await;
    // Already revoked rows still resolve owned; deleting again
    // is idempotent at the store layer.
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn bootstrap_claim_requires_session_and_serializes() {
    let seed = seeded().await;
    let first = make_user(&seed.store, "First", "first@example.com").await;
    let second = make_user(&seed.store, "Second", "second@example.com").await;
    let raw_first = session_for(&seed.store, first.id).await;
    let raw_second = session_for(&seed.store, second.id).await;

    // LocalImplicit (no session) refuses.
    let (status, _) = send_json(
        router(seed.state.clone()),
        "POST",
        "/api/bootstrap/claim",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body) = session_json(
        seed.state.clone(),
        &raw_first,
        "POST",
        "/api/bootstrap/claim",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["claimed"], true);
    assert_eq!(body["userId"], first.id.to_string());

    let (status, _) = session_json(
        seed.state.clone(),
        &raw_second,
        "POST",
        "/api/bootstrap/claim",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn openclaw_prompt_requires_ceo_agent_or_invite_permission() {
    let seed = seeded().await;
    let ceo_raw = "ceo-key-for-test";
    let eng_raw = "engineer-key-for-test";
    for (agent_id, raw) in [(seed.ceo_id, ceo_raw), (seed.engineer_id, eng_raw)] {
        seed.store
            .insert_agent_key(
                agent_id,
                seed.company_id,
                "t",
                &hash_agent_key(raw),
                "user-1",
            )
            .await
            .expect("agent key");
    }
    let uri = format!("/api/companies/{}/openclaw/invite-prompt", seed.company_id);

    let req = with_bearer(
        request("POST", &uri)
            .body(Body::from(json!({ "agentMessage": "join me" }).to_string()))
            .expect("request"),
        ceo_raw,
    );
    let (status, created) = send(router(seed.state.clone()), req).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["allowedJoinTypes"], "agent");
    assert!(
        created["token"]
            .as_str()
            .is_some_and(|t| t.starts_with("pcp_invite_"))
    );

    let req = with_bearer(
        request("POST", &uri)
            .body(Body::from(json!({}).to_string()))
            .expect("request"),
        eng_raw,
    );
    let (status, _) = send(router(seed.state.clone()), req).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn invite_validation_expiry_and_viewer_gate_negatives() {
    let seed = seeded().await;

    // Unknown body fields refuse loudly.
    let (status, _) = create_invite_via_api(&seed, json!({ "bogus": 1 })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Bad join-type enum refuses.
    let (status, _) = create_invite_via_api(&seed, json!({ "allowedJoinTypes": "aliens" })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Expired token (seeded directly in the store) refuses on
    // both token sub-routes.
    let raw_token = "pcp_invite_expired_test_token_0123456789";
    seed.store
        .create_invite(
            Some(seed.company_id),
            "company_join",
            &sha256_hex(raw_token),
            "both",
            None,
            paperclip_domain::now() - Duration::hours(1),
            None,
        )
        .await
        .expect("expired invite");
    let (status, _) = send(
        router(seed.state.clone()),
        request("GET", &format!("/api/invites/{raw_token}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send_json(
        router(seed.state.clone()),
        "POST",
        &format!("/api/invites/{raw_token}/accept"),
        json!({ "requestType": "agent", "agentName": "Late" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Viewer-role session lacks users:invite.
    let viewer = make_user(&seed.store, "Vera", "vera@example.com").await;
    seed.store
        .ensure_membership(
            seed.company_id,
            "user",
            &viewer.id.to_string(),
            Some("viewer"),
        )
        .await
        .expect("viewer membership");
    let raw = session_for(&seed.store, viewer.id).await;
    let (status, _) = session_json(
        seed.state.clone(),
        &raw,
        "POST",
        &format!("/api/companies/{}/invites", seed.company_id),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Agent accept without a name refuses validation.
    let (status, created) =
        create_invite_via_api(&seed, json!({ "allowedJoinTypes": "agent" })).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str().expect("token").to_owned();
    let (status, _) = send_json(
        router(seed.state.clone()),
        "POST",
        &format!("/api/invites/{token}/accept"),
        json!({ "requestType": "agent" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn agent_invite_defaults_clamped_to_creator() {
    let seed = seeded().await;
    // The creator has no default role grants and holds only the
    // explicit users:invite grant.
    let creator = make_user(&seed.store, "Ivy", "ivy@example.com").await;
    seed.store
        .ensure_membership(seed.company_id, "user", &creator.id.to_string(), None)
        .await
        .expect("creator membership");
    seed.store
        .set_principal_grants(
            seed.company_id,
            "user",
            &creator.id.to_string(),
            &[("users:invite".to_owned(), None)],
            None,
        )
        .await
        .expect("invite grant");
    let raw = session_for(&seed.store, creator.id).await;

    // Smuggled agent defaults beyond the creator's keys refuse
    // loud at creation (403), for agent-only and both invites.
    for allowed in ["agent", "both"] {
        let (status, body) = session_json(
            seed.state.clone(),
            &raw,
            "POST",
            &format!("/api/companies/{}/invites", seed.company_id),
            json!({
                "allowedJoinTypes": allowed,
                "defaultsPayload": { "agent": { "grants": [
                    { "permissionKey": "joins:approve", "scope": null },
                    { "permissionKey": "users:invite", "scope": null },
                ] } },
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{allowed}: {body}");
    }

    // Scoped smuggled grants refuse loud too.
    let (status, body) = session_json(
        seed.state.clone(),
        &raw,
        "POST",
        &format!("/api/companies/{}/invites", seed.company_id),
        json!({
            "allowedJoinTypes": "agent",
            "defaultsPayload": { "agent": { "grants": [
                { "permissionKey": "users:invite", "scope": { "x": 1 } },
            ] } },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Defaults within the creator's held keys pass.
    let (status, body) = session_json(
        seed.state.clone(),
        &raw,
        "POST",
        &format!("/api/companies/{}/invites", seed.company_id),
        json!({
            "allowedJoinTypes": "agent",
            "defaultsPayload": { "agent": { "grants": [
                { "permissionKey": "users:invite", "scope": null },
            ] } },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn agent_approve_filters_grants_to_approver_holdings() {
    let seed = seeded().await;
    // LocalImplicit (holds every key) mints an agent invite whose
    // defaults carry manage-permissions + joins:approve.
    let (status, created) = create_invite_via_api(
        &seed,
        json!({
            "allowedJoinTypes": "agent",
            "defaultsPayload": { "agent": { "grants": [
                { "permissionKey": "users:manage_permissions", "scope": null },
                { "permissionKey": "joins:approve", "scope": null },
            ] } },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str().expect("token").to_owned();

    let (status, joined) = send_json(
        router(seed.state.clone()),
        "POST",
        &format!("/api/invites/{token}/accept"),
        json!({ "requestType": "agent", "agentName": "Rob2" }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{joined}");
    let join_id = joined["id"].as_str().expect("join id").to_owned();

    // The approver holds only the explicit joins:approve grant.
    let approver = make_user(&seed.store, "Ann", "ann@example.com").await;
    seed.store
        .ensure_membership(seed.company_id, "user", &approver.id.to_string(), None)
        .await
        .expect("approver membership");
    seed.store
        .set_principal_grants(
            seed.company_id,
            "user",
            &approver.id.to_string(),
            &[("joins:approve".to_owned(), None)],
            None,
        )
        .await
        .expect("approve grant");
    let raw = session_for(&seed.store, approver.id).await;

    let (status, approved) = session_json(
        seed.state.clone(),
        &raw,
        "POST",
        &format!(
            "/api/companies/{}/join-requests/{join_id}/approve",
            seed.company_id
        ),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    let agent_id = approved["createdAgentId"]
        .as_str()
        .expect("created agent")
        .to_owned();

    // Minted null-scope grants are limited to what the approver
    // holds: joins:approve kept, manage-permissions filtered.
    let grants = seed
        .store
        .list_principal_grants(seed.company_id, "agent", &agent_id)
        .await
        .expect("agent grants");
    let null_scope_keys: Vec<&str> = grants
        .iter()
        .filter(|row| row["scope"].is_null())
        .filter_map(|row| row["permissionKey"].as_str())
        .collect();
    assert!(
        null_scope_keys.contains(&"joins:approve"),
        "approver-held key must mint: {grants:?}"
    );
    assert!(
        !null_scope_keys.contains(&"users:manage_permissions"),
        "unheld key must not mint: {grants:?}"
    );
}

async fn join_route(
    seed: &Seed,
    method: &str,
    path: &str,
    body: Value,
    session: Option<&str>,
    bearer: Option<&str>,
) -> (StatusCode, Value) {
    let mut req = request(method, path)
        .body(Body::from(body.to_string()))
        .expect("join request");
    if let Some(session) = session {
        req = with_session(req, session);
    }
    if let Some(bearer) = bearer {
        req = with_bearer(req, bearer);
    }
    req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
        IpAddr::from([127, 0, 0, 8]),
        49152,
    )));
    let response = paperclip_server::app(seed.state.clone())
        .oneshot(req)
        .await
        .expect("oneshot");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn pending_agent_join(seed: &Seed, requester: Option<Uuid>) -> Uuid {
    let raw = format!("test-agent-invite-{}", Uuid::new_v4());
    let invite = seed
        .store
        .create_invite(
            Some(seed.company_id),
            "company_join",
            &sha256_hex(&raw),
            "agent",
            Some(&json!({"agent": {"grants": [{"permissionKey": "joins:approve"}]}})),
            paperclip_domain::now() + Duration::hours(1),
            None,
        )
        .await
        .expect("agent invite");
    let invite_id = invite["id"].as_str().unwrap().parse().unwrap();
    let requester = requester.map(|id| id.to_string());
    let pending = seed
        .store
        .create_join_request(
            invite_id,
            seed.company_id,
            "agent",
            "127.0.0.8",
            requester.as_deref(),
            None,
            Some("Incoming"),
            None,
            None,
            None,
        )
        .await
        .expect("pending agent join");
    pending["id"].as_str().unwrap().parse().unwrap()
}

async fn approve_agent_join(
    seed: &Seed,
    join: Uuid,
    session: Option<&str>,
    bearer: Option<&str>,
) -> (StatusCode, Value) {
    join_route(
        seed,
        "POST",
        &format!(
            "/api/companies/{}/join-requests/{join}/approve",
            seed.company_id
        ),
        json!({}),
        session,
        bearer,
    )
    .await
}

async fn claim_agent_join(seed: &Seed, join: Uuid, secret: &Value) -> (StatusCode, Value) {
    join_route(
        seed,
        "POST",
        &format!("/api/join-requests/{join}/claim-api-key"),
        json!({ "claimSecret": secret }),
        None,
        None,
    )
    .await
}

async fn use_claimed_agent_key(seed: &Seed, claimed: &Value, responsible: &str) {
    let token = claimed["token"].as_str().expect("claimed token");
    let (status, agent) = join_route(
        seed,
        "GET",
        &format!("/api/agents/{}", claimed["agentId"].as_str().unwrap()),
        Value::Null,
        None,
        Some(token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{agent}");
    let (_, company, stamped_user) = seed
        .store
        .agent_by_key_hash(&hash_agent_key(token))
        .await
        .expect("agent key lookup")
        .expect("live key");
    assert_eq!(company, seed.company_id);
    assert_eq!(stamped_user, responsible);
}

#[tokio::test]
async fn agent_approver_delegates_from_its_responsible_user_or_requester() {
    let seed = seeded().await;
    let user = make_user(&seed.store, "Member", "member@example.test").await;
    let user_id = user.id.to_string();
    seed.store
        .ensure_membership(seed.company_id, "user", &user_id, Some("operator"))
        .await
        .unwrap();
    let approver_id = seed.ceo_id.to_string();
    seed.store
        .set_principal_grants(
            seed.company_id,
            "agent",
            &approver_id,
            &[("joins:approve".to_owned(), None)],
            None,
        )
        .await
        .unwrap();

    // Run-identity step 1 (D3/D5): an agent approver stamps NULL;
    // the claim falls back to the requesting user, else NULL.
    for (approval_responsible, requester, expected_stamped) in [
        (&*user_id, None, ""),
        ("", Some(user.id), &*user_id),
        ("unknown", Some(user.id), &*user_id),
    ] {
        let token = format!("pc_test_join_{}", Uuid::new_v4().simple());
        seed.store
            .insert_agent_key(
                seed.ceo_id,
                seed.company_id,
                "approver",
                &hash_agent_key(&token),
                approval_responsible,
            )
            .await
            .unwrap();
        let join = pending_agent_join(&seed, requester).await;
        let (status, approved) = approve_agent_join(&seed, join, None, Some(&token)).await;
        assert_eq!(status, StatusCode::OK, "{approved}");
        assert_eq!(approved["approvedByUserId"], Value::Null, "{approved}");
        let (status, claimed) = claim_agent_join(&seed, join, &approved["claimSecret"]).await;
        assert_eq!(status, StatusCode::CREATED, "{claimed}");
        use_claimed_agent_key(&seed, &claimed, expected_stamped).await;

        let events = seed
            .store
            .list_activity(
                seed.company_id,
                &paperclip_db::resource_visibility::ReadScope::System,
                20,
            )
            .await
            .unwrap();
        let event = events
            .iter()
            .find(|event| event["entityId"] == json!(join) && event["action"] == "join.approved")
            .expect("join approval activity");
        assert_eq!(event["actorType"], "agent");
        assert_eq!(event["actorId"], approver_id);
    }

    // A run token names "unknown" when its run has no responsible
    // user. Step 1 (D3): an unattributed agent approver still
    // approves; the stamp is NULL and the claim falls back to
    // NULL (no requesting user either).
    let token = format!("pc_test_join_{}", Uuid::new_v4().simple());
    seed.store
        .insert_agent_key(
            seed.ceo_id,
            seed.company_id,
            "unattributed approver",
            &hash_agent_key(&token),
            "unknown",
        )
        .await
        .unwrap();
    let join = pending_agent_join(&seed, None).await;
    let (status, approved) = approve_agent_join(&seed, join, None, Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["approvedByUserId"], Value::Null, "{approved}");
    let (status, claimed) = claim_agent_join(&seed, join, &approved["claimSecret"]).await;
    assert_eq!(status, StatusCode::CREATED, "{claimed}");
    use_claimed_agent_key(&seed, &claimed, "").await;
}

#[tokio::test]
async fn join_approval_rejects_unavailable_responsible_user_without_side_effects() {
    let seed = seeded().await;
    let admin = make_user(&seed.store, "Admin", "admin@example.test").await;
    seed.store
        .set_user_instance_admin(admin.id, true)
        .await
        .unwrap();
    let session = session_for(&seed.store, admin.id).await;
    let join = pending_agent_join(&seed, None).await;
    // Run-identity step 1 (D3): approving needs no delegation —
    // the board approver is stamped; the kept claim-time
    // delegation (D5) is what refuses the unavailable person.
    let (status, approved) = approve_agent_join(&seed, join, Some(&session), None).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["approvedByUserId"], admin.id.to_string());
    assert_eq!(
        seed.store.list_agents(seed.company_id).await.unwrap().len(),
        3
    );
    let (status, body) = claim_agent_join(&seed, join, &approved["claimSecret"]).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        body["error"],
        "Responsible user is unavailable for this company"
    );
    let approved_row = seed.store.get_join_request(join).await.unwrap().unwrap();
    assert_eq!(approved_row["status"], "approved");
    assert_eq!(approved_row["claimSecretConsumedAt"], Value::Null);
    assert!(
        seed.store
            .list_agent_keys(
                approved["createdAgentId"]
                    .as_str()
                    .unwrap()
                    .parse()
                    .unwrap(),
            )
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn join_claim_survives_a_responsible_user_membership_repair() {
    let seed = seeded().await;
    let user = make_user(&seed.store, "Owner", "owner@example.test").await;
    let user_id = user.id.to_string();
    let session = session_for(&seed.store, user.id).await;
    let member = seed
        .store
        .ensure_membership(seed.company_id, "user", &user_id, Some("owner"))
        .await
        .unwrap();
    let join = pending_agent_join(&seed, None).await;
    let (status, approved) = approve_agent_join(&seed, join, Some(&session), None).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    sqlx::query("UPDATE company_memberships SET status = 'archived' WHERE id = ?")
        .bind(member["id"].as_str().unwrap())
        .execute(seed.store.pool())
        .await
        .unwrap();

    let (status, error) = claim_agent_join(&seed, join, &json!("incorrect-test-secret")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{error}");
    let secret = &approved["claimSecret"];
    let (status, error) = claim_agent_join(&seed, join, secret).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{error}");
    assert_eq!(
        error["error"],
        "Responsible user is unavailable for this company"
    );
    let approved_row = seed.store.get_join_request(join).await.unwrap().unwrap();
    assert_eq!(approved_row["claimSecretConsumedAt"], Value::Null);
    assert!(
        seed.store
            .list_agent_keys(
                approved["createdAgentId"]
                    .as_str()
                    .unwrap()
                    .parse()
                    .unwrap(),
            )
            .await
            .unwrap()
            .is_empty()
    );

    seed.store
        .ensure_membership(seed.company_id, "user", &user_id, Some("owner"))
        .await
        .unwrap();
    let (status, claimed) = claim_agent_join(&seed, join, secret).await;
    assert_eq!(status, StatusCode::CREATED, "{claimed}");
    use_claimed_agent_key(&seed, &claimed, &user_id).await;
}

#[tokio::test]
async fn restricted_board_keys_cannot_approve_agent_joins() {
    let seed = seeded().await;
    let owner = make_user(&seed.store, "Owner", "owner@example.test").await;
    seed.store
        .ensure_membership(
            seed.company_id,
            "user",
            &owner.id.to_string(),
            Some("owner"),
        )
        .await
        .unwrap();
    for (profile, scopes) in [(Some("ci"), None), (None, Some(r#"["write"]"#))] {
        let token = format!("pcp_board_test_{}", Uuid::new_v4().simple());
        seed.store
            .create_board_key(
                owner.id,
                Some(seed.company_id),
                "restricted",
                &sha256_hex(&token),
                scopes,
                profile,
                None,
            )
            .await
            .unwrap();
        let join = pending_agent_join(&seed, None).await;
        let (status, body) = approve_agent_join(&seed, join, None, Some(&token)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "Scoped or profile-locked board API keys cannot manage agent API keys"
        );
        let pending = seed.store.get_join_request(join).await.unwrap().unwrap();
        assert_eq!(pending["status"], "pending_approval");
        assert_eq!(pending["createdAgentId"], Value::Null);
        assert_eq!(pending["claimSecretHash"], Value::Null);
    }

    let token = "pcp_board_test_unrestricted";
    seed.store
        .create_board_key(
            owner.id,
            Some(seed.company_id),
            "unrestricted",
            &sha256_hex(token),
            None,
            None,
            None,
        )
        .await
        .unwrap();
    let join = pending_agent_join(&seed, None).await;
    let (status, approved) = approve_agent_join(&seed, join, None, Some(token)).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    let (status, claimed) = claim_agent_join(&seed, join, &approved["claimSecret"]).await;
    assert_eq!(status, StatusCode::CREATED, "{claimed}");
    use_claimed_agent_key(&seed, &claimed, &owner.id.to_string()).await;
}

#[tokio::test]
async fn restricted_board_keys_cannot_list_mint_or_revoke_agent_keys() {
    let seed = seeded().await;
    let owner = make_user(&seed.store, "Owner", "owner@example.test").await;
    seed.store
        .ensure_membership(
            seed.company_id,
            "user",
            &owner.id.to_string(),
            Some("owner"),
        )
        .await
        .unwrap();
    let existing_hash = hash_agent_key("pc_test_existing_agent_key");
    let key = seed
        .store
        .insert_agent_key(
            seed.engineer_id,
            seed.company_id,
            "existing",
            &existing_hash,
            &owner.id.to_string(),
        )
        .await
        .unwrap();
    let keys = format!("/api/agents/{}/keys", seed.engineer_id);
    let key_path = format!("{keys}/{key}");
    for (profile, scopes) in [(Some("ci"), None), (None, Some(r#"["write"]"#))] {
        let token = format!("pcp_board_test_{}", Uuid::new_v4().simple());
        seed.store
            .create_board_key(
                owner.id,
                Some(seed.company_id),
                "restricted",
                &sha256_hex(&token),
                scopes,
                profile,
                None,
            )
            .await
            .unwrap();
        for (method, path, payload) in [
            ("GET", keys.as_str(), Value::Null),
            ("POST", keys.as_str(), json!({"name": "another"})),
            ("DELETE", key_path.as_str(), Value::Null),
        ] {
            let (status, resp) = join_route(&seed, method, path, payload, None, Some(&token)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method}: {resp}");
            assert_eq!(
                resp["error"],
                "Scoped or profile-locked board API keys cannot manage agent API keys"
            );
        }
    }
    assert!(
        seed.store
            .agent_by_key_hash(&existing_hash)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        seed.store
            .list_agent_keys(seed.engineer_id)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn nobody_joins_with_an_adapter_that_is_switched_off() {
    let seed = seeded().await;
    let join = pending_agent_join(&seed, None).await;
    for (off, expected) in [
        (true, StatusCode::UNPROCESSABLE_ENTITY),
        (false, StatusCode::OK),
    ] {
        let switched = seed.store.switch_adapter("process", off, "admin");
        switched.await.unwrap();
        let (status, told) = approve_agent_join(&seed, join, None, None).await;
        assert_eq!(status, expected, "{told}");
    }
}
