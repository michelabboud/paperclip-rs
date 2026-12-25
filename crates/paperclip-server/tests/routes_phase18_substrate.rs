//! Phase 18 Z1 HTTP tests (contract
//! `docs/plans/2026-12-09-phase18-contract.md` section 5.1
//! pins 3, 5, 7): issue `sourceTrust` stamp at HTTP create +
//! child create (prealloc id + resolver; board null; denied
//! 403; client stamp ignored; PATCH no-restamp), comment
//! `authorType`/`onBehalfOfUserId` attribution with the four
//! widened projection keys, and the recent-comments
//! conversation branch (live but untaken — seeded by raw
//! UPDATE, no creator). Resolve-from-comment is only for
//! the run of an agent.
//!
//! Oneshot against in-memory SQLite the test itself creates;
//! no ports bound, no real CLIs. Board via the loopback
//! `local_trusted` seam, agents via Bearer keys / run token.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use paperclip_db::{NewIssue, Store};
use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
use paperclip_server::auth::{hash_agent_key, sha256_hex};
use paperclip_server::config::Config;
use paperclip_server::services::run_token::mint_run_token;
use paperclip_server::{AppState, routes_core, routes_issues, routes_mcp4};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const RUN_SECRET: &str = "phase18-z1-run-secret-0123456789abcdef";
const STAMP: &str = "2026-01-01T00:00:00Z";

struct Seed {
    company: Uuid,
    project: Uuid,
    agent_low: Uuid,
    agent_std: Uuid,
    agent_denied: Uuid,
    resp_low: String,
    resp_std: String,
    issue: Uuid,
    run_low: Uuid,
    token_low: String,
}

async fn make_agent(
    store: &Store,
    company: Uuid,
    name: &str,
    key: &str,
    label: &str,
) -> (Uuid, String) {
    // Run-identity D10/D11 fixture: the responsible person
    // is a real active member (the loader only recognizes
    // UUID responsible ids). Returns (agent id, responsible
    // user id string) for the attribution pins.
    let user = store
        .create_user(
            name,
            &format!("{label}-{}@example.com", Uuid::new_v4()),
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
            Some("user-1"),
            false,
        )
        .await
        .expect("agent");
    store
        .insert_agent_key(agent.id, company, "t", &hash_agent_key(key), &responsible)
        .await
        .expect("agent key");
    (agent.id, responsible)
}

async fn set_permissions(store: &Store, agent: Uuid, permissions: Value) {
    sqlx::query("UPDATE agents SET permissions = ? WHERE id = ?")
        .bind(permissions.to_string())
        .bind(agent.to_string())
        .execute(store.pool())
        .await
        .expect("set permissions");
}

fn low_permissions(company: Uuid, project: Uuid) -> Value {
    json!({
        "authorizationPolicy": {
            "trustPreset": "low_trust_review",
            "trustBoundary": {
                "mode": "low_trust_review",
                "companyId": company.to_string(),
                "projectIds": [project.to_string()],
            }
        }
    })
}

async fn make_issue(store: &Store, company: Uuid, title: &str) -> Uuid {
    store
        .create_issue(
            company,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: title.to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: None,
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("issue")
        .id
}

async fn setup() -> (axum::Router, Store, Seed) {
    let store = Store::connect_memory().await.expect("memory store");
    let company = store.create_company("Alpha", "ALA").await.expect("company");
    let project = store
        .create_project(company.id, None, "Proj", None)
        .await
        .expect("project")
        .id;
    let (agent_low, resp_low) = make_agent(&store, company.id, "Low", "key-low", "owner-low").await;
    set_permissions(&store, agent_low, low_permissions(company.id, project)).await;
    let (agent_std, resp_std) =
        make_agent(&store, company.id, "Worker", "key-std", "owner-std").await;
    let (agent_denied, _resp_denied) =
        make_agent(&store, company.id, "Denied", "key-denied", "owner-denied").await;
    set_permissions(
        &store,
        agent_denied,
        json!({ "trustPreset": "low_trust_review" }),
    )
    .await;
    let issue = make_issue(&store, company.id, "Seed issue").await;
    let run_low = {
        let id = paperclip_domain::new_id();
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', ?, 'running', ?, ?)",
        )
        .bind(id.to_string())
        .bind(company.id.to_string())
        .bind(agent_low.to_string())
        .bind(issue.to_string())
        .bind(STAMP)
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("run row");
        id
    };
    let token_low = mint_run_token(
        RUN_SECRET.as_bytes(),
        "default",
        agent_low,
        company.id,
        run_low,
        "owner-low",
    );
    store
        .set_run_token(
            run_low,
            &sha256_hex(&token_low),
            paperclip_domain::now() + time::Duration::hours(1),
        )
        .await
        .expect("set run token");
    let config = Config::from_getter(|key| match key {
        "PAPERCLIP_SIGNING_SECRET" => Some(RUN_SECRET.to_owned()),
        _ => None,
    })
    .expect("test config");
    let state = AppState::new(store.clone(), config);
    let router = routes_core::routes()
        .merge(routes_issues::routes())
        .merge(routes_mcp4::routes())
        .with_state(state);
    (
        router,
        store,
        Seed {
            company: company.id,
            project,
            agent_low,
            agent_std,
            agent_denied,
            resp_low,
            resp_std,
            issue,
            run_low,
            token_low,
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

fn stamp(at: time::OffsetDateTime) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    at.to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("canonical stamp")
}

async fn restamp_comments(store: &Store, ids: &[Uuid]) {
    let base = paperclip_domain::now() - time::Duration::hours(2);
    for (index, id) in ids.iter().enumerate() {
        let at = stamp(base + time::Duration::minutes(index as i64));
        sqlx::query("UPDATE issue_comments SET created_at = ? WHERE id = ?")
            .bind(at)
            .bind(id.to_string())
            .execute(store.pool())
            .await
            .expect("restamp comment");
    }
}

async fn seed_comments(store: &Store, seed: &Seed, issue: Uuid, count: usize) -> Vec<Uuid> {
    let mut ids = Vec::with_capacity(count);
    for index in 0..count {
        let id = store
            .create_comment(
                seed.company,
                issue,
                Some(seed.agent_std),
                None,
                None,
                &format!("c{index}"),
                None,
                None,
            )
            .await
            .expect("seed comment");
        ids.push(id);
    }
    restamp_comments(store, &ids).await;
    ids
}

#[tokio::test]
async fn board_create_stamps_null_and_ignores_client_stamp() {
    let (router, store, seed) = setup().await;
    let uri = format!("/api/companies/{}/issues", seed.company);
    let (status, body) = send(
        router,
        "POST",
        &uri,
        None,
        Some(json!({
            "title": "Board issue",
            "description": "keep me",
            "projectId": seed.project.to_string(),
            "sourceTrust": {
                "preset": "low_trust_review",
                "disposition": "quarantined",
                "sourceIssueId": "bogus",
            },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let obj = body.as_object().expect("issue object");
    assert!(obj.contains_key("sourceTrust"), "{body}");
    assert_eq!(body["sourceTrust"], Value::Null, "{body}");
    assert_eq!(body["description"], json!("keep me"));
    assert_eq!(body["conversationSessionGeneration"], json!(0));
    assert!(!obj.contains_key("conversationAgentId"), "{body}");
    let id: Uuid = body["id"].as_str().expect("id").parse().expect("uuid");
    let stored = store.get_issue(id).await.expect("stored issue");
    assert_eq!(stored.source_trust, None);
    assert_eq!(stored.conversation_agent_id, None);
    assert_eq!(stored.conversation_session_generation, 0);
}

#[tokio::test]
async fn run_token_low_agent_create_stamps_quarantined() {
    let (router, store, seed) = setup().await;
    let uri = format!("/api/companies/{}/issues", seed.company);
    let (status, body) = send(
        router,
        "POST",
        &uri,
        Some(&seed.token_low),
        Some(json!({
            "title": "Low issue",
            "projectId": seed.project.to_string(),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["id"].as_str().expect("id").to_owned();
    assert_eq!(body["sourceTrust"]["preset"], json!("low_trust_review"));
    assert_eq!(body["sourceTrust"]["disposition"], json!("quarantined"));
    assert_eq!(body["sourceTrust"]["sourceIssueId"], json!(id));
    assert_eq!(
        body["sourceTrust"]["sourceAgentId"],
        json!(seed.agent_low.to_string())
    );
    assert_eq!(
        body["sourceTrust"]["sourceRunId"],
        json!(seed.run_low.to_string())
    );
    let stored_id: Uuid = id.parse().expect("uuid");
    let stored = store.get_issue(stored_id).await.expect("stored issue");
    assert_eq!(stored.source_trust, Some(body["sourceTrust"].clone()));
}

#[tokio::test]
async fn standard_agent_create_stamps_null() {
    let (router, _store, seed) = setup().await;
    let uri = format!("/api/companies/{}/issues", seed.company);
    let (status, body) = send(
        router,
        "POST",
        &uri,
        Some("key-std"),
        Some(json!({
            "title": "Standard issue",
            "projectId": seed.project.to_string(),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["sourceTrust"], Value::Null, "{body}");
}

#[tokio::test]
async fn denied_preset_create_403s_and_writes_no_row() {
    let (router, store, seed) = setup().await;
    assert_eq!(
        store.get_agent(seed.agent_denied).await.expect("agent").id,
        seed.agent_denied
    );
    let before = store
        .list_issues(seed.company, None, None)
        .await
        .expect("issues before")
        .len();
    let uri = format!("/api/companies/{}/issues", seed.company);
    let (status, body) = send(
        router,
        "POST",
        &uri,
        Some("key-denied"),
        Some(json!({ "title": "Denied issue" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body["error"].is_string(), "{body}");
    let after = store
        .list_issues(seed.company, None, None)
        .await
        .expect("issues after")
        .len();
    assert_eq!(after, before);
}

#[tokio::test]
async fn child_create_stamps_identically() {
    let (router, _store, seed) = setup().await;
    let parent = seed.issue;
    let uri = format!("/api/issues/{parent}/children");
    let (status, body) = send(
        router,
        "POST",
        &uri,
        Some("key-low"),
        Some(json!({
            "title": "Child issue",
            "projectId": seed.project.to_string(),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["id"].as_str().expect("id").to_owned();
    assert_eq!(body["parentId"], json!(parent.to_string()));
    assert_eq!(body["sourceTrust"]["preset"], json!("low_trust_review"));
    assert_eq!(body["sourceTrust"]["disposition"], json!("quarantined"));
    assert_eq!(body["sourceTrust"]["sourceIssueId"], json!(id));
    assert_eq!(
        body["sourceTrust"]["sourceAgentId"],
        json!(seed.agent_low.to_string())
    );
    assert_eq!(body["sourceTrust"]["sourceRunId"], Value::Null);
}

#[tokio::test]
async fn patch_description_leaves_stamp_unchanged() {
    let (router, store, seed) = setup().await;
    let uri = format!("/api/companies/{}/issues", seed.company);
    let (status, created) = send(
        router.clone(),
        "POST",
        &uri,
        Some("key-low"),
        Some(json!({
            "title": "Patchable issue",
            "description": "v1",
            "projectId": seed.project.to_string(),
            "assigneeAgentId": seed.agent_low.to_string(),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().expect("id").to_owned();
    let stamp_before = created["sourceTrust"].clone();
    assert_eq!(stamp_before["disposition"], json!("quarantined"));
    let patch_uri = format!("/api/issues/{id}");
    let (status, body) = send(
        router,
        "PATCH",
        &patch_uri,
        Some("key-low"),
        Some(json!({
            "description": "v2",
            "sourceTrust": { "preset": "bogus" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["description"], json!("v2"));
    assert_eq!(body["sourceTrust"], stamp_before, "{body}");
    let stored_id: Uuid = id.parse().expect("uuid");
    let stored = store.get_issue(stored_id).await.expect("stored issue");
    assert_eq!(stored.source_trust, Some(stamp_before));
}

#[tokio::test]
async fn agent_and_board_comment_attribution() {
    let (router, store, seed) = setup().await;
    let uri = format!("/api/issues/{}/comments", seed.issue);
    let (status, created) = send(
        router.clone(),
        "POST",
        &uri,
        Some("key-std"),
        Some(json!({ "body": "agent note" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["authorType"], json!("agent"), "{created}");
    assert_eq!(
        created["onBehalfOfUserId"],
        json!(seed.resp_std),
        "{created}"
    );
    assert_eq!(created["createdByRunId"], Value::Null, "{created}");
    assert_eq!(
        created["conversationSessionGeneration"],
        Value::Null,
        "{created}"
    );
    let (status, created) = send(
        router.clone(),
        "POST",
        &uri,
        None,
        Some(json!({ "body": "board note" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["authorType"], json!("user"), "{created}");
    assert_eq!(created["onBehalfOfUserId"], Value::Null, "{created}");
    assert_eq!(created["authorUserId"], json!("local-board"), "{created}");
    // List projection carries all four widened keys on each row.
    let (status, listed) = send(router, "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let rows = listed.as_array().expect("comment rows");
    assert_eq!(rows.len(), 2, "{listed}");
    for row in rows {
        let obj = row.as_object().expect("comment object");
        for key in [
            "authorType",
            "createdByRunId",
            "conversationSessionGeneration",
            "onBehalfOfUserId",
        ] {
            assert!(obj.contains_key(key), "{row}");
        }
    }
    let stored = store.list_comments(seed.issue).await.expect("comments");
    let agent_row = stored
        .iter()
        .find(|row| row["body"] == json!("agent note"))
        .expect("agent row");
    assert_eq!(agent_row["authorType"], json!("agent"));
    assert_eq!(agent_row["onBehalfOfUserId"], json!(seed.resp_std));
    let board_row = stored
        .iter()
        .find(|row| row["body"] == json!("board note"))
        .expect("board row");
    assert_eq!(board_row["authorType"], json!("user"));
    assert_eq!(board_row["onBehalfOfUserId"], Value::Null);
}

#[tokio::test]
async fn recent_nonconversation_omits_oldest_comment_id() {
    let (router, store, seed) = setup().await;
    let issue = make_issue(&store, seed.company, "Chatty").await;
    let human = store
        .create_comment(
            seed.company,
            issue,
            None,
            Some("user-1"),
            None,
            "first human",
            None,
            None,
        )
        .await
        .expect("human comment");
    let agents = seed_comments(&store, &seed, issue, 2).await;
    let mut ids = vec![human];
    ids.extend(agents.iter().copied());
    restamp_comments(&store, &ids).await;
    let uri = format!("/api/issues/{issue}/recent-comments");
    let (status, body) = send(router, "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let obj = body.as_object().expect("recent object");
    assert!(!obj.contains_key("oldestCommentId"), "{body}");
    let comments = body["comments"].as_array().expect("comments");
    let got: Vec<String> = comments
        .iter()
        .map(|c| c["id"].as_str().expect("id").to_owned())
        .collect();
    assert_eq!(
        got,
        vec![ids[0].to_string(), ids[2].to_string(), ids[1].to_string()],
        "{body}"
    );
    assert_eq!(body["latestCommentId"], json!(ids[2].to_string()));
    assert_eq!(body["hasMore"], json!(false));
}

async fn mark_conversation(store: &Store, seed: &Seed, issue: Uuid) {
    sqlx::query("UPDATE issues SET conversation_agent_id = ? WHERE id = ?")
        .bind(seed.agent_std.to_string())
        .bind(issue.to_string())
        .execute(store.pool())
        .await
        .expect("mark conversation");
}

#[tokio::test]
async fn recent_conversation_branch_windows() {
    let (router, store, seed) = setup().await;
    // 21 comments -> newest 20, hasMore, oldest = 20th included.
    let issue21 = make_issue(&store, seed.company, "Conv21").await;
    mark_conversation(&store, &seed, issue21).await;
    let ids21 = seed_comments(&store, &seed, issue21, 21).await;
    let uri = format!("/api/issues/{issue21}/recent-comments");
    let (status, body) = send(router.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let comments = body["comments"].as_array().expect("comments");
    assert_eq!(comments.len(), 20, "{body}");
    assert_eq!(comments[0]["id"], json!(ids21[20].to_string()), "{body}");
    assert_eq!(comments[19]["id"], json!(ids21[1].to_string()), "{body}");
    assert_eq!(body["latestCommentId"], json!(ids21[20].to_string()));
    assert_eq!(body["oldestCommentId"], json!(ids21[1].to_string()));
    assert_eq!(body["hasMore"], json!(true));
    // Exactly 20 -> hasMore false, oldest = first.
    let issue20 = make_issue(&store, seed.company, "Conv20").await;
    mark_conversation(&store, &seed, issue20).await;
    let ids20 = seed_comments(&store, &seed, issue20, 20).await;
    let uri = format!("/api/issues/{issue20}/recent-comments");
    let (status, body) = send(router.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["comments"].as_array().expect("comments").len(), 20);
    assert_eq!(body["latestCommentId"], json!(ids20[19].to_string()));
    assert_eq!(body["oldestCommentId"], json!(ids20[0].to_string()));
    assert_eq!(body["hasMore"], json!(false), "{body}");
    // Empty -> latest/oldest present and null.
    let issue0 = make_issue(&store, seed.company, "Conv0").await;
    mark_conversation(&store, &seed, issue0).await;
    let uri = format!("/api/issues/{issue0}/recent-comments");
    let (status, body) = send(router, "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let obj = body.as_object().expect("recent object");
    assert!(obj.contains_key("oldestCommentId"), "{body}");
    assert_eq!(body["comments"], json!([]));
    assert_eq!(body["latestCommentId"], Value::Null, "{body}");
    assert_eq!(body["oldestCommentId"], Value::Null, "{body}");
    assert_eq!(body["hasMore"], json!(false));
}

/// Conversation owner clause (run-identity D10, replacing
/// the Phase-18 participant gate): the conversation agent
/// acting for the owner person reads the transcript; any
/// other same-company agent — and any non-owner board —
/// answers concealed 404.
#[tokio::test]
async fn recent_conversation_non_participant_gets_404() {
    let (router, store, seed) = setup().await;
    let issue = make_issue(&store, seed.company, "ConvGate").await;
    mark_conversation(&store, &seed, issue).await;
    seed_comments(&store, &seed, issue, 2).await;
    // D10: the conversation carries a person owner
    // (agent_std's responsible member).
    sqlx::query("UPDATE issues SET conversation_user_id = ? WHERE id = ?")
        .bind(&seed.resp_std)
        .bind(issue.to_string())
        .execute(store.pool())
        .await
        .expect("set conversation owner");
    let uri = format!("/api/issues/{issue}/recent-comments");
    // Conversation agent participant (agent_std) reads.
    let (status, body) = send(router.clone(), "GET", &uri, Some("key-std"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["comments"].as_array().expect("comments").len() == 2,
        "{body}"
    );
    // Same-company non-participant agent gets 404, no transcript.
    let (status, body) = send(router.clone(), "GET", &uri, Some("key-low"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // Board non-owner is concealed under D10 (the Phase-18
    // gate let any board read).
    let (status, body) = send(router.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // AND semantics (D10): agent_low IS the owner person
    // now but is not the conversation agent, so still 404
    // (the Phase-18 OR arm used to read here).
    sqlx::query("UPDATE issues SET conversation_user_id = ? WHERE id = ?")
        .bind(&seed.resp_low)
        .bind(issue.to_string())
        .execute(store.pool())
        .await
        .expect("set conversation user");
    let (status, body) = send(router.clone(), "GET", &uri, Some("key-low"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // An agent that is neither participant still gets 404.
    let _other = make_agent(&store, seed.company, "Other", "key-other", "owner-other").await;
    let (status, body) = send(router, "GET", &uri, Some("key-other"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// The unverified-run branch (contract pin 7) is unreachable
/// over HTTP today: the run-token extractor pre-binds the run
/// row (company + agent + live status) before any handler
/// runs, and API-key actors carry `run_id: None`. The create
/// route passes the actor run through unchanged, so the
/// branch is pinned here at resolver level with its exact
/// stamp shape.
#[tokio::test]
async fn unverified_run_resolver_stamps_quarantined() {
    use paperclip_server::services::trust_preset::{
        ActorSourceTrustState, IssueTrustContext, SourceTrustActor,
        resolve_actor_source_trust_state,
    };
    let (_router, store, seed) = setup().await;
    let bogus_run = Uuid::new_v4();
    let state = resolve_actor_source_trust_state(
        &store,
        &IssueTrustContext {
            issue_id: seed.issue,
            company_id: seed.company,
            project_id: None,
        },
        &SourceTrustActor {
            agent_id: Some(seed.agent_std),
            run_id: Some(bogus_run),
        },
    )
    .await
    .expect("resolver state");
    let ActorSourceTrustState::UnverifiedRun { source_trust } = state else {
        panic!("expected UnverifiedRun, got {state:?}");
    };
    assert_eq!(source_trust["preset"], json!("low_trust_review"));
    assert_eq!(source_trust["disposition"], json!("quarantined"));
    assert_eq!(source_trust["sourceIssueId"], json!(seed.issue.to_string()));
    assert_eq!(
        source_trust["sourceAgentId"],
        json!(seed.agent_std.to_string())
    );
    assert_eq!(source_trust["sourceRunId"], json!(bogus_run.to_string()));
}

#[tokio::test]
async fn resolve_from_comment_refuses_the_board() {
    let (router, _store, seed) = setup().await;
    let uri = format!(
        "/api/issues/{}/interactions/{}/resolve-from-comment",
        seed.issue,
        Uuid::new_v4()
    );
    let (status, body) = send(router, "POST", &uri, None, Some(json!({}))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}
