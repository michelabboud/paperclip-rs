//! Phase 11 S1 sourceTrust HTTP tests: board-only policy writers,
//! agent-PATCH permissions regression, comment stamping/redaction,
//! and checkout retain-denied. Oneshot against in-memory SQLite
//! (no ports bound, no real CLIs); board via the loopback
//! local_trusted seam, agents via Bearer keys.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use paperclip_db::NewIssue;
use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
use paperclip_server::auth::hash_agent_key;
use paperclip_server::config::Config;
use paperclip_server::{AppState, routes_core, routes_issues};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

struct Seed {
    company: Uuid,
    agent: Uuid,
    project: Uuid,
    issue: Uuid,
}

async fn make_agent(store: &paperclip_db::Store, company: Uuid, name: &str, key: &str) -> Uuid {
    // Run-identity D10/D11 fixture: the responsible person
    // is a real active member (the loader only recognizes
    // UUID responsible ids).
    let user = store
        .create_user(
            "User One",
            &format!("user-one-{}@example.com", Uuid::new_v4()),
            None,
        )
        .await
        .expect("responsible user");
    store
        .ensure_membership(company, "user", &user.id.to_string(), Some("member"))
        .await
        .expect("responsible membership");
    let responsible = user.id.to_string();
    let agent = store
        .create_agent(
            company,
            name,
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some(responsible.as_str()),
            false,
        )
        .await
        .expect("agent");
    store
        .insert_agent_key(agent.id, company, "t", &hash_agent_key(key), &responsible)
        .await
        .expect("agent key");
    agent.id
}

async fn setup() -> (axum::Router, paperclip_db::Store, Seed) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let company = store.create_company("Alpha", "ALA").await.expect("company");
    let agent = make_agent(&store, company.id, "Worker", "key-a").await;
    let _agent_std = make_agent(&store, company.id, "Reader", "key-b").await;
    let project = store
        .create_project(company.id, None, "Proj", None)
        .await
        .expect("project")
        .id;
    let issue = store
        .create_issue(
            company.id,
            NewIssue {
                project_id: Some(project),
                goal_id: None,
                parent_id: None,
                title: "Issue A".to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: Some(agent),
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("issue")
        .id;
    let config = Config::from_getter(|_| None).expect("local_trusted config");
    let state = AppState::new(store.clone(), config);
    let router = routes_core::routes()
        .merge(routes_issues::routes())
        .with_state(state);
    (
        router,
        store,
        Seed {
            company: company.id,
            agent,
            project,
            issue,
        },
    )
}

async fn send(
    router: axum::Router,
    method: &str,
    uri: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost");
    if let Some(key) = key {
        builder = builder.header("authorization", format!("Bearer {key}"));
    }
    let payload = match body {
        Some(value) => {
            builder = builder.header("content-type", "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let mut request = builder.body(payload).expect("request");
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::new(
            std::net::IpAddr::from([127, 0, 0, 1]),
            49152,
        )));
    let response = router.oneshot(request).await.expect("oneshot");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

fn low_policy(company: Uuid, issue: Uuid) -> Value {
    json!({
        "authorizationPolicy": {
            "trustPreset": "low_trust_review",
            "trustBoundary": {
                "mode": "low_trust_review",
                "companyId": company.to_string(),
                "rootIssueId": issue.to_string(),
            }
        }
    })
}

#[tokio::test]
async fn project_policy_writer_is_board_only() {
    let (router, store, seed) = setup().await;
    let uri = format!("/api/projects/{}", seed.project);
    let policy = low_policy(seed.company, seed.issue);

    // Agent set and agent null-clear both 403.
    for payload in [
        json!({ "executionWorkspacePolicy": policy.clone() }),
        json!({ "executionWorkspacePolicy": null }),
    ] {
        let (status, body) =
            send(router.clone(), "PATCH", &uri, Some("key-a"), Some(payload)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            json!("executionWorkspacePolicy can only be set by board users")
        );
    }
    assert!(
        store
            .get_project_execution_policy(seed.project)
            .await
            .expect("policy")
            .is_none()
    );

    // Board validation failures 422.
    for payload in [
        json!({ "executionWorkspacePolicy": {"trustPreset": "bogus"} }),
        json!({ "executionWorkspacePolicy": {"authorizationPolicy": {"trustBoundary": {"mode": "low_trust_review", "rootIssueId": "not-a-guid"}}} }),
        json!({ "executionWorkspacePolicy": "text" }),
    ] {
        let (status, body) = send(router.clone(), "PATCH", &uri, None, Some(payload)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    // Board set + read-back; absent key leaves policy unchanged.
    let (status, body) = send(
        router.clone(),
        "PATCH",
        &uri,
        None,
        Some(json!({ "executionWorkspacePolicy": policy })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["executionWorkspacePolicy"]["authorizationPolicy"]["trustPreset"],
        json!("low_trust_review")
    );
    let (status, body) = send(
        router.clone(),
        "PATCH",
        &uri,
        None,
        Some(json!({ "name": "Renamed" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        store
            .get_project_execution_policy(seed.project)
            .await
            .expect("policy")
            .is_some()
    );

    // Board null clears.
    let (status, body) = send(
        router.clone(),
        "PATCH",
        &uri,
        None,
        Some(json!({ "executionWorkspacePolicy": null })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["executionWorkspacePolicy"], Value::Null);
    assert!(
        store
            .get_project_execution_policy(seed.project)
            .await
            .expect("policy")
            .is_none()
    );
}

#[tokio::test]
async fn issue_policy_writer_is_board_only() {
    let (router, store, seed) = setup().await;
    let uri = format!("/api/issues/{}", seed.issue);
    let policy = low_policy(seed.company, seed.issue);

    for payload in [
        json!({ "executionPolicy": policy.clone() }),
        json!({ "executionPolicy": null }),
    ] {
        let (status, body) =
            send(router.clone(), "PATCH", &uri, Some("key-a"), Some(payload)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    assert!(
        store
            .get_issue_execution_policy(seed.issue)
            .await
            .expect("policy")
            .is_none()
    );

    let (status, body) = send(
        router.clone(),
        "PATCH",
        &uri,
        None,
        Some(json!({ "executionPolicy": {"trustPreset": "bogus"} })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (status, body) = send(
        router.clone(),
        "PATCH",
        &uri,
        None,
        Some(json!({ "executionPolicy": policy })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["executionPolicy"]["authorizationPolicy"]["trustPreset"],
        json!("low_trust_review")
    );

    // Absent key unchanged.
    let (status, body) = send(
        router.clone(),
        "PATCH",
        &uri,
        None,
        Some(json!({ "title": "Retitled" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        store
            .get_issue_execution_policy(seed.issue)
            .await
            .expect("policy")
            .is_some()
    );

    let (status, body) = send(
        router.clone(),
        "PATCH",
        &uri,
        None,
        Some(json!({ "executionPolicy": null })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["executionPolicy"], Value::Null);
    assert!(
        store
            .get_issue_execution_policy(seed.issue)
            .await
            .expect("policy")
            .is_none()
    );
}

#[tokio::test]
async fn agent_self_patch_cannot_set_permissions() {
    let (router, store, seed) = setup().await;
    let before = store
        .get_agent_permissions(seed.agent)
        .await
        .expect("permissions before");
    let uri = format!("/api/agents/{}", seed.agent);
    let forged = json!({
        "permissions": {
            "authorizationPolicy": {"trustPreset": "low_trust_review"}
        }
    });
    // Agent self-patch: outside the {name,title,capabilities} allowlist.
    let (status, body) = send(
        router.clone(),
        "PATCH",
        &uri,
        Some("key-a"),
        Some(forged.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // Board patch accepts the body shape but never writes permissions.
    let (status, body) = send(router.clone(), "PATCH", &uri, None, Some(forged)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let after = store
        .get_agent_permissions(seed.agent)
        .await
        .expect("permissions after");
    assert_eq!(after, before);
}

#[tokio::test]
async fn low_comment_stamps_and_redacts_for_standard_reader() {
    let (router, store, seed) = setup().await;
    store
        .set_issue_execution_policy(
            seed.company,
            seed.issue,
            &low_policy(seed.company, seed.issue),
        )
        .await
        .expect("low policy");
    let uri = format!("/api/issues/{}/comments", seed.issue);
    let bogus_run = Uuid::new_v4();
    let (status, created) = send(
        router.clone(),
        "POST",
        &uri,
        Some("key-a"),
        Some(json!({ "body": "low comment body", "runId": bogus_run.to_string() })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["body"], json!("low comment body"));

    // Stored stamp: quarantined, API-key run null (body runId ignored).
    let stored = store.list_comments(seed.issue).await.expect("comments");
    assert_eq!(stored.len(), 1);
    let stamp = &stored[0]["sourceTrust"];
    assert_eq!(stamp["preset"], json!("low_trust_review"));
    assert_eq!(stamp["disposition"], json!("quarantined"));
    assert_eq!(stamp["sourceAgentId"], json!(seed.agent.to_string()));
    assert_eq!(stamp["sourceRunId"], Value::Null);
    let run_col: Option<String> =
        sqlx::query_scalar("SELECT created_by_run_id FROM issue_comments WHERE issue_id = ?")
            .bind(seed.issue.to_string())
            .fetch_one(store.pool())
            .await
            .expect("run column");
    assert_eq!(run_col, None);

    // Exposure resolves from the issue context: while the issue
    // policy is still low, every agent reader is positively
    // low-trust and reads raw (contract S1.4).
    let (status, body) = send(router.clone(), "GET", &uri, Some("key-b"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body[0]["body"], json!("low comment body"));

    // Once the issue policy clears, the same reader resolves
    // standard and the retained stamp redacts; board stays raw.
    store
        .set_issue_execution_policy(seed.company, seed.issue, &Value::Null)
        .await
        .expect("clear policy");
    let (status, body) = send(router.clone(), "GET", &uri, Some("key-b"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body[0]["body"],
        json!(paperclip_server::services::trust_preset::LOW_TRUST_QUARANTINED_BODY)
    );
    let (status, body) = send(router.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body[0]["body"], json!("low comment body"));
}

#[tokio::test]
async fn checkout_retain_denied_settles_failed_and_403s() {
    let (router, store, seed) = setup().await;
    store
        .set_issue_execution_policy(
            seed.company,
            seed.issue,
            &json!({ "trustPreset": "low_trust_review" }),
        )
        .await
        .expect("denied policy");
    let uri = format!("/api/issues/{}/checkout", seed.issue);
    let (status, body) = send(
        router.clone(),
        "POST",
        &uri,
        Some("key-a"),
        Some(json!({ "agentId": seed.agent.to_string() })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let row: (String, Option<String>) = sqlx::query_as(
        "SELECT status, error FROM heartbeat_runs WHERE issue_id = ? \
         ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(seed.issue.to_string())
    .fetch_one(store.pool())
    .await
    .expect("run row");
    assert_eq!(row.0, "failed");
    assert!(
        row.1
            .as_deref()
            .unwrap_or_default()
            .starts_with("trust_preset_denied: missing_low_trust_boundary_scope:"),
        "unexpected run error: {:?}",
        row.1
    );
}
