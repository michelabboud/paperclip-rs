//! Board tree control through the production router. No listeners or vendor processes.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use paperclip_adapters::{
    Adapter, AdapterError, AdapterEvent, ExecCtx, ExecResult, ProbeOk, Registry,
};
use paperclip_db::tree_control::{HoldOptions, TreeControlActor, TreeMode};
use paperclip_db::{NewIssue, Store, StoreError};
use paperclip_domain::{AdapterType, AgentRole, HeartbeatRunStatus, IssuePriority, IssueStatus};
use paperclip_server::auth::{hash_agent_key, sha256_hex};
use paperclip_server::config::Config;
use paperclip_server::services::heartbeat::{self, RunOutcome};
use paperclip_server::services::run_token::mint_run_token;
use paperclip_server::{AppState, app};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

const AGENT_KEY: &str = "phase44-agent-fixture";
const BOARD_KEY: &str = "phase44-board-fixture";
const RUN_SECRET: &str = "phase44-test-signing-secret-0123456789";
const TEST_TIMEOUT: Duration = Duration::from_secs(6);

struct Fixture {
    store: Store,
    router: Router,
    company: Uuid,
    agent: Uuid,
}

fn fixture_config(authenticated: bool) -> Config {
    Config::from_getter(|key| match key {
        "PAPERCLIP_DEPLOYMENT_MODE" if authenticated => Some("authenticated".into()),
        "PAPERCLIP_SIGNING_SECRET" => Some(RUN_SECRET.into()),
        // Neither the router nor its providers should inspect a real application's home.
        "PAPERCLIP_HOME" => Some(
            std::env::temp_dir()
                .join(format!("phase44-home-{}", Uuid::new_v4()))
                .to_string_lossy()
                .into_owned(),
        ),
        _ => None,
    })
    .unwrap()
}

impl Fixture {
    async fn new(authenticated: bool) -> Self {
        Self::from_store(Store::connect_memory().await.unwrap(), authenticated).await
    }

    async fn from_store(store: Store, authenticated: bool) -> Self {
        let company = store
            .create_company("Tree control", "TREE")
            .await
            .unwrap()
            .id;
        let agent = store
            .create_agent(
                company,
                "Worker",
                AgentRole::Engineer,
                &AdapterType::new("process").unwrap(),
                &json!({}),
                None,
                false,
            )
            .await
            .unwrap()
            .id;
        store
            .insert_agent_key(
                agent,
                company,
                "tree test",
                &hash_agent_key(AGENT_KEY),
                "test-user",
            )
            .await
            .unwrap();
        let config = fixture_config(authenticated);
        let router = app(AppState::new(store.clone(), config));
        Self {
            store,
            router,
            company,
            agent,
        }
    }

    async fn issue(&self, parent: Option<Uuid>, status: IssueStatus, assigned: bool) -> Uuid {
        seed_issue(
            &self.store,
            self.company,
            parent,
            status,
            assigned.then_some(self.agent),
        )
        .await
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        key: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost");
        if let Some(key) = key {
            request = request.header("authorization", format!("Bearer {key}"));
        }
        let payload = if let Some(body) = body {
            request = request.header("content-type", "application/json");
            Body::from(body.to_string())
        } else {
            Body::empty()
        };
        let mut request = request.body(payload).unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 0))));
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        self.send("POST", path, None, Some(body)).await
    }

    async fn hold(&self, issue: Uuid, mode: &str, expected: StatusCode) -> Value {
        let (status, result) = self
            .post(
                &format!("/api/issues/{issue}/tree-holds"),
                json!({"mode": mode}),
            )
            .await;
        assert_eq!(status, expected, "{result}");
        result
    }

    async fn move_issue(&self, issue: Uuid, parent: Uuid) {
        sqlx::query("UPDATE issues SET parent_id = ? WHERE id = ?")
            .bind(parent.to_string())
            .bind(issue.to_string())
            .execute(self.store.pool())
            .await
            .unwrap();
    }
}

async fn seed_issue(
    store: &Store,
    company: Uuid,
    parent: Option<Uuid>,
    status: IssueStatus,
    agent: Option<Uuid>,
) -> Uuid {
    let issue = store
        .create_issue(
            company,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: parent,
                title: "Issue tree route fixture".into(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: agent,
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .unwrap();
    store
        .set_issue_status(issue.id, status, None)
        .await
        .unwrap();
    issue.id
}

#[tokio::test]
async fn every_route_requires_board_and_conceals_foreign_or_private_roots() {
    let f = Fixture::new(true).await;
    let local = f.issue(None, IssueStatus::Todo, true).await;
    let private = f.issue(None, IssueStatus::Todo, true).await;
    sqlx::query("UPDATE issues SET visibility = 'private' WHERE id = ?")
        .bind(private.to_string())
        .execute(f.store.pool())
        .await
        .unwrap();
    let foreign_company = f
        .store
        .create_company("Other company", "OTHR")
        .await
        .unwrap()
        .id;
    let foreign = seed_issue(&f.store, foreign_company, None, IssueStatus::Todo, None).await;
    let user = f
        .store
        .create_user("Board user", "phase44@example.test", None)
        .await
        .unwrap();
    f.store
        .ensure_membership(f.company, "user", &user.id.to_string(), Some("member"))
        .await
        .unwrap();
    f.store
        .create_board_key(
            user.id,
            Some(f.company),
            "board test",
            &hash_agent_key(BOARD_KEY),
            None,
            None,
            None,
        )
        .await
        .unwrap();
    let missing_hold = Uuid::new_v4();
    for (method, suffix, body) in [
        (
            "POST",
            "tree-control/preview".to_owned(),
            Some(json!({"mode": "pause"})),
        ),
        (
            "POST",
            "tree-holds".to_owned(),
            Some(json!({"mode": "pause"})),
        ),
        ("GET", "tree-control/state".to_owned(), None),
        ("GET", "tree-holds".to_owned(), None),
        ("GET", format!("tree-holds/{missing_hold}"), None),
        (
            "POST",
            format!("tree-holds/{missing_hold}/release"),
            Some(json!({})),
        ),
    ] {
        let path = format!("/api/issues/{local}/{suffix}");
        assert_eq!(
            f.send(method, &path, None, body.clone()).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            f.send(method, &path, Some(AGENT_KEY), body.clone()).await.0,
            StatusCode::FORBIDDEN
        );
        for hidden in [private, foreign, Uuid::new_v4()] {
            let path = format!("/api/issues/{hidden}/{suffix}");
            let (status, value) = f.send(method, &path, Some(BOARD_KEY), body.clone()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{value}");
            assert_eq!(value["error"], "Root issue not found");
        }
    }
    let (status, preview) = f
        .send(
            "POST",
            &format!("/api/issues/{local}/tree-control/preview"),
            Some(BOARD_KEY),
            Some(json!({"mode": "pause"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
}

#[tokio::test]
async fn viewer_can_read_tree_state_but_gets_a_read_only_refusal_for_preview_and_pause() {
    let f = Fixture::new(true).await;
    let root = f.issue(None, IssueStatus::Todo, true).await;
    let viewer = f
        .store
        .create_user("Viewer", "tree-viewer@example.test", None)
        .await
        .unwrap();
    f.store
        .ensure_membership(f.company, "user", &viewer.id.to_string(), Some("viewer"))
        .await
        .unwrap();
    f.store
        .create_board_key(
            viewer.id,
            Some(f.company),
            "viewer test",
            &hash_agent_key(BOARD_KEY),
            None,
            None,
            None,
        )
        .await
        .unwrap();
    let state = f
        .send(
            "GET",
            &format!("/api/issues/{root}/tree-control/state"),
            Some(BOARD_KEY),
            None,
        )
        .await;
    assert_eq!(state.0, StatusCode::OK, "{}", state.1);
    for route in ["tree-control/preview", "tree-holds"] {
        let (status, body) = f
            .send(
                "POST",
                &format!("/api/issues/{root}/{route}"),
                Some(BOARD_KEY),
                Some(json!({"mode": "pause"})),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Viewer access is read-only");
    }
}

#[tokio::test]
async fn preview_pause_list_detail_and_release_expose_the_snapshot() {
    let f = Fixture::new(false).await;
    let root = f.issue(None, IssueStatus::Todo, false).await;
    let child = f.issue(Some(root), IssueStatus::Todo, true).await;
    let terminal = f.issue(Some(root), IssueStatus::Done, true).await;
    let other = f.issue(None, IssueStatus::Todo, false).await;
    let base = format!("/api/issues/{root}");
    let reference = f
        .store
        .get_issue(root)
        .await
        .unwrap()
        .identifier
        .unwrap()
        .to_lowercase();
    let (status, preview) = f
        .post(
            &format!("/api/issues/{reference}/tree-control/preview"),
            json!({"mode": "pause"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["totals"]["totalIssues"], 3);
    assert_eq!(preview["totals"]["affectedIssues"], 2);
    assert_eq!(preview["skippedIssues"][0]["id"], json!(terminal));
    assert_eq!(preview["releasePolicy"], json!({"strategy": "manual"}));
    assert!(
        f.store
            .active_issue_tree_pause(f.company, child)
            .await
            .unwrap()
            .is_none()
    );

    let (status, created) = f.post(
        &format!("{base}/tree-holds"),
        json!({"mode": "pause", "reason": "  board review  ", "releasePolicy": {"note": "  review  "}}),
    ).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["hold"]["id"].as_str().unwrap();
    assert_eq!(created["hold"]["reason"], "board review");
    assert_eq!(created["hold"]["releasePolicy"]["note"], "review");
    assert_eq!(created["hold"]["createdByUserId"], "local-board");
    assert_eq!(created["hold"]["members"].as_array().unwrap().len(), 3);
    let (_, state) = f
        .send(
            "GET",
            &format!("/api/issues/{child}/tree-control/state"),
            None,
            None,
        )
        .await;
    assert_eq!(state["activePauseHold"]["holdId"], id);
    assert_eq!(state["activePauseHold"]["rootIssueId"], json!(root));
    assert_eq!(state["activePauseHold"]["isRoot"], false);

    let holds = format!("{base}/tree-holds");
    let (_, list) = f
        .send(
            "GET",
            &format!("{holds}?status=active&mode=pause"),
            None,
            None,
        )
        .await;
    assert_eq!(list[0]["id"], id);
    assert!(list[0].get("members").is_none());
    let (_, list) = f
        .send("GET", &format!("{holds}?includeMembers=true"), None, None)
        .await;
    assert_eq!(list[0]["members"].as_array().unwrap().len(), 3);
    let (_, detail) = f.send("GET", &format!("{holds}/{id}"), None, None).await;
    assert_eq!(detail, created["hold"]);

    let (status, _) = f
        .send(
            "GET",
            &format!("/api/issues/{other}/tree-holds/{id}"),
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let wrong_root = f
        .post(
            &format!("/api/issues/{other}/tree-holds/{id}/release"),
            json!({}),
        )
        .await;
    let absent = f
        .post(
            &format!("/api/issues/{other}/tree-holds/{}/release", Uuid::new_v4()),
            json!({}),
        )
        .await;
    assert_eq!(absent.0, StatusCode::NOT_FOUND);
    assert_eq!(wrong_root, absent);
    let (_, active) = f.send("GET", &format!("{holds}/{id}"), None, None).await;
    assert_eq!(active["status"], "active");

    let release = format!("{holds}/{id}/release");
    let (status, released) = f
        .post(&release, json!({"metadata": {"wakeAgents": true}}))
        .await;
    assert_eq!(status, StatusCode::OK, "{released}");
    assert_eq!(released["status"], "released");
    assert_eq!(released["releasePolicy"]["note"], "review");
    assert_eq!(released["releaseMetadata"]["wakeAgents"], true);
    assert_eq!(
        f.store
            .claim_next_run(f.agent)
            .await
            .unwrap()
            .unwrap()
            .issue_id,
        Some(child)
    );
    assert!(f.store.claim_next_run(f.agent).await.unwrap().is_none());
    let (status, _) = f.post(&release, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, state) = f
        .send("GET", &format!("{base}/tree-control/state"), None, None)
        .await;
    assert_eq!(state, json!({"activePauseHold": null}));
}

#[tokio::test]
async fn invalid_input_is_explicit_and_has_no_hold_side_effect() {
    let f = Fixture::new(false).await;
    let root = f.issue(None, IssueStatus::Todo, true).await;
    let holds = format!("/api/issues/{root}/tree-holds");
    for input in [
        json!({"mode": "bogus"}),
        json!({"mode": "pause", "reason": " "}),
        json!({"mode": "pause", "reason": "x".repeat(1001)}),
        json!({"mode": "pause", "extra": true}),
        json!({"mode": "pause", "metadata": []}),
        json!({"mode": "pause", "releasePolicy": {"note": "x".repeat(501)}}),
        json!({"mode": "pause", "releasePolicy": {"strategy": "after_active_runs_finish"}}),
    ] {
        let (status, response) = f.post(&holds, input).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{response}");
    }
    assert_eq!(
        f.send("GET", &format!("{holds}/bad-uuid"), None, None)
            .await
            .0,
        StatusCode::BAD_REQUEST,
    );
    assert_eq!(
        f.post(&format!("{holds}/bad-uuid/release"), json!({}))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let (_, holds) = f.send("GET", &holds, None, None).await;
    assert_eq!(holds, json!([]));
}

#[tokio::test]
async fn resume_cancel_and_restore_apply_current_state_and_record_operations() {
    let f = Fixture::new(false).await;
    let root = f.issue(None, IssueStatus::InProgress, true).await;
    let child = f.issue(Some(root), IssueStatus::Todo, true).await;
    let pause = f.hold(child, "pause", StatusCode::CREATED).await;
    let resume = f.hold(root, "resume", StatusCode::OK).await;
    assert_eq!(resume["hold"]["status"], "released");
    assert_eq!(resume["resumedPauseHoldIds"], json!([pause["hold"]["id"]]));

    let cancel = f.hold(root, "cancel", StatusCode::CREATED).await;
    assert_eq!(cancel["hold"]["status"], "active");
    assert_eq!(
        f.store.get_issue(root).await.unwrap().status,
        IssueStatus::Cancelled
    );
    assert_eq!(
        f.store.get_issue(child).await.unwrap().status,
        IssueStatus::Cancelled
    );
    f.store
        .set_issue_status(child, IssueStatus::Blocked, None)
        .await
        .unwrap();
    let (status, restore) = f
        .post(
            &format!("/api/issues/{root}/tree-holds"),
            json!({"mode": "restore", "metadata": {"wakeAgents": true}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{restore}");
    assert_eq!(restore["hold"]["status"], "released");
    assert_eq!(
        restore["hold"]["releaseMetadata"]["releasedCancelHoldIds"],
        json!([cancel["hold"]["id"]])
    );
    assert_eq!(
        f.store.get_issue(root).await.unwrap().status,
        IssueStatus::Todo
    );
    assert_eq!(
        f.store.get_issue(child).await.unwrap().status,
        IssueStatus::Blocked
    );
    assert_eq!(
        f.store
            .claim_next_run(f.agent)
            .await
            .unwrap()
            .unwrap()
            .issue_id,
        Some(root)
    );
    assert!(f.store.claim_next_run(f.agent).await.unwrap().is_none());
}

#[tokio::test]
async fn manual_wakeup_and_both_checkout_routes_observe_the_hold() {
    let f = Fixture::new(false).await;
    let root = f.issue(None, IssueStatus::Todo, true).await;
    let child = f.issue(None, IssueStatus::Todo, true).await;
    let manual = format!("/api/agents/{}/wakeup", f.agent);
    let (status, queued) = f.post(&manual, json!({"issueId": child})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    let pause = f.hold(root, "pause", StatusCode::CREATED).await;
    f.move_issue(child, root).await;
    let checkout = format!("/api/issues/{child}/checkout");
    for (path, input) in [
        (
            &manual,
            json!({"issueId": child, "source": "issue.comment"}),
        ),
        (&checkout, json!({})),
        (&checkout, json!({"runId": queued["id"]})),
    ] {
        let (status, conflict) = f.post(path, input).await;
        assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
        assert_eq!(conflict["code"], "issue_paused");
        assert_eq!(conflict["details"]["holdId"], pause["hold"]["id"]);
    }
    assert!(!f.store.get_issue(child).await.unwrap().is_locked());

    let wrapped = heartbeat::wake(
        &f.store,
        f.company,
        f.agent,
        Some(child),
        "assignment",
        &json!({}),
        None,
        None,
        None,
    )
    .await;
    assert!(
        matches!(wrapped, Err(StoreError::IssuePaused(_))),
        "{wrapped:?}"
    );
    let (status, diagnostics) = f
        .send(
            "GET",
            &format!("/api/issues/{child}/diagnostics/wakes"),
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{diagnostics}");
    assert!(
        diagnostics["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| {
                event["action"] == "issue.tree_hold_wakeup_deferred"
                    && event["holdId"] == pause["hold"]["id"]
            })
    );
    assert!(f.store.claim_next_run(f.agent).await.unwrap().is_none());
}

#[tokio::test]
async fn verified_board_comment_can_run_during_a_pause() {
    let f = Fixture::new(false).await;
    let root = f.issue(None, IssueStatus::Todo, true).await;
    let child = f.issue(Some(root), IssueStatus::Todo, true).await;
    f.hold(root, "pause", StatusCode::CREATED).await;
    let (status, comment) = f
        .post(
            &format!("/api/issues/{child}/comments"),
            json!({"body": "Follow up on this"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{comment}");
    let path = format!("/api/agents/{}/wakeup", f.agent);
    assert_eq!(
        f.post(&path, json!({"issueId": root, "commentId": comment["id"]}))
            .await
            .0,
        StatusCode::NOT_FOUND,
    );
    assert_eq!(
        f.send(
            "POST",
            &path,
            Some(AGENT_KEY),
            Some(json!({"issueId": child, "commentId": comment["id"]}))
        )
        .await
        .0,
        StatusCode::FORBIDDEN,
    );
    let (status, queued) = f
        .post(&path, json!({"issueId": child, "commentId": comment["id"]}))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    let claimed = f.store.claim_next_run(f.agent).await.unwrap().unwrap();
    assert_eq!(json!(claimed.id), queued["id"]);
    assert_eq!(
        f.post(
            &format!("/api/issues/{child}/checkout"),
            json!({"runId": claimed.id})
        )
        .await
        .0,
        StatusCode::CREATED
    );
    assert!(
        f.store
            .active_issue_tree_pause(f.company, child)
            .await
            .unwrap()
            .is_some()
    );
}

struct WaitingAdapter {
    started: Mutex<Option<oneshot::Sender<(Uuid, CancellationToken)>>>,
}

#[async_trait::async_trait]
impl Adapter for WaitingAdapter {
    fn type_id(&self) -> &str {
        "process"
    }

    async fn probe(&self, _ctx: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        panic!("tree-control tests never probe an adapter")
    }

    async fn execute(
        &self,
        ctx: &ExecCtx,
        _events: mpsc::Sender<AdapterEvent>,
    ) -> Result<ExecResult, AdapterError> {
        self.started
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send((ctx.run_id, ctx.cancellation.clone()))
            .unwrap();
        ctx.cancellation.cancelled().await;
        Err(AdapterError::Cancelled)
    }
}

async fn start_waiting_adapter(
    f: &Fixture,
    issue: Uuid,
) -> (Uuid, CancellationToken, tokio::task::JoinHandle<RunOutcome>) {
    start_waiting_adapter_with_shutdown(f, issue, CancellationToken::new()).await
}

async fn wake_issue(f: &Fixture, issue: Uuid) -> Uuid {
    let queued = heartbeat::wake(
        &f.store,
        f.company,
        f.agent,
        Some(issue),
        "assignment",
        &json!({}),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    queued.id
}

async fn start_waiting_adapter_with_shutdown(
    f: &Fixture,
    issue: Uuid,
    shutdown: CancellationToken,
) -> (Uuid, CancellationToken, tokio::task::JoinHandle<RunOutcome>) {
    let queued = wake_issue(f, issue).await;
    let (started, receive) = oneshot::channel();
    let mut registry = Registry::new();
    registry.register(Arc::new(WaitingAdapter {
        started: Mutex::new(Some(started)),
    }));
    let store = f.store.clone();
    let agent_id = f.agent;
    let runner = tokio::spawn(async move {
        heartbeat::run_once_with_shutdown(&store, &registry, agent_id, None, None, None, &shutdown)
            .await
            .unwrap()
            .unwrap()
    });
    let (run, token) = tokio::time::timeout(TEST_TIMEOUT, receive)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run, queued);
    (run, token, runner)
}

#[tokio::test]
async fn ordinary_self_release_still_allows_pause_and_direct_cancel() {
    for pause in [true, false] {
        let f = Fixture::new(false).await;
        let issue = f.issue(None, IssueStatus::InProgress, true).await;
        let (run, token, runner) = start_waiting_adapter(&f, issue).await;
        let (status, body) = f
            .send(
                "POST",
                &format!("/api/issues/{issue}/release"),
                Some(AGENT_KEY),
                Some(json!({"runId": run})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!f.store.get_issue(issue).await.unwrap().is_locked());
        assert!(!token.is_cancelled());
        let next = wake_issue(&f, issue).await;
        assert_ne!(next, run);
        assert!(f.store.claim_next_run(f.agent).await.unwrap().is_none());
        if pause {
            let hold = f.hold(issue, "pause", StatusCode::CREATED).await;
            assert!(token.is_cancelled());
            let result = tokio::time::timeout(TEST_TIMEOUT, runner)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(result.run.status, HeartbeatRunStatus::Cancelled);
            let hold_id = hold["hold"]["id"].as_str().unwrap();
            assert_eq!(
                f.post(
                    &format!("/api/issues/{issue}/tree-holds/{hold_id}/release"),
                    json!({}),
                )
                .await
                .0,
                StatusCode::OK
            );
            assert_eq!(
                f.store
                    .claim_next_run(f.agent)
                    .await
                    .unwrap()
                    .unwrap()
                    .issue_id,
                Some(issue)
            );
        } else {
            f.store.cancel_run(run).await.unwrap();
            let result = tokio::time::timeout(TEST_TIMEOUT, runner)
                .await
                .unwrap()
                .unwrap();
            assert!(token.is_cancelled());
            assert_eq!(result.run.status, HeartbeatRunStatus::Cancelled);
            assert_eq!(
                f.store.claim_next_run(f.agent).await.unwrap().unwrap().id,
                next
            );
        }
    }
}

#[tokio::test]
async fn force_release_can_start_a_second_run_without_stopping_the_first() {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    let (first, first_token, first_runner) = start_waiting_adapter(&f, issue).await;
    let (status, body) = f
        .post(
            &format!("/api/issues/{issue}/admin/force-release"),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (second, second_token, second_runner) = start_waiting_adapter(&f, issue).await;
    assert_ne!(first, second);
    assert!(!first_token.is_cancelled());
    assert!(!second_token.is_cancelled());
    assert_eq!(
        f.store.get_run(first).await.unwrap().status,
        HeartbeatRunStatus::Running
    );
    assert_eq!(
        f.store.get_run(second).await.unwrap().status,
        HeartbeatRunStatus::Running
    );
    f.store.cancel_run(first).await.unwrap();
    assert!(heartbeat::signal_cancel(&first));
    tokio::time::timeout(TEST_TIMEOUT, first_runner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        f.store.get_issue(issue).await.unwrap().checkout_run_id,
        Some(second)
    );
    f.store.cancel_run(second).await.unwrap();
    assert!(heartbeat::signal_cancel(&second));
    tokio::time::timeout(TEST_TIMEOUT, second_runner)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn shutdown_records_an_interruption_and_preserves_an_earlier_operator_cancel() {
    for operator_first in [true, false] {
        let f = Fixture::new(false).await;
        let issue = f.issue(None, IssueStatus::Todo, true).await;
        let stop = CancellationToken::new();
        let (run, token, runner) =
            start_waiting_adapter_with_shutdown(&f, issue, stop.clone()).await;
        let expected = if operator_first {
            f.store.cancel_run(run).await.unwrap().error
        } else {
            Some("interrupted by server shutdown".to_owned())
        };
        stop.cancel();
        assert!(token.is_cancelled());
        let result = tokio::time::timeout(TEST_TIMEOUT, runner)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.run.status, HeartbeatRunStatus::Cancelled);
        assert_eq!(result.run.error, expected);
        assert!(!f.store.get_issue(issue).await.unwrap().is_locked());
        assert!(f.store.claim_next_run(f.agent).await.unwrap().is_none());
    }
}

struct GatedAdapter {
    started: Mutex<Option<oneshot::Sender<CancellationToken>>>,
    finish: Mutex<Option<oneshot::Receiver<()>>>,
    report_cost: bool,
}

#[async_trait::async_trait]
impl Adapter for GatedAdapter {
    fn type_id(&self) -> &str {
        "process"
    }

    async fn probe(&self, _: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        panic!("unexpected probe")
    }

    async fn execute(
        &self,
        ctx: &ExecCtx,
        events: mpsc::Sender<AdapterEvent>,
    ) -> Result<ExecResult, AdapterError> {
        self.started
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(ctx.cancellation.clone())
            .unwrap();
        if self.report_cost {
            events
                .send(AdapterEvent::Usage(
                    json!({"input_tokens": 3, "costUsd": 0.25}),
                ))
                .await
                .unwrap();
        }
        let finish = self.finish.lock().unwrap().take().unwrap();
        tokio::select! {
            biased;
            _ = ctx.cancellation.cancelled() => Err(AdapterError::Cancelled),
            _ = finish => Ok(ExecResult {
                exit_code: Some(0), signal: None, timed_out: false, error: None,
                stdout_tail: String::new(), stderr_tail: String::new(),
            }),
        }
    }
}

fn gated_adapter(
    report_cost: bool,
) -> (
    Registry,
    oneshot::Receiver<CancellationToken>,
    oneshot::Sender<()>,
) {
    let (started, receive) = oneshot::channel();
    let (finish, signal) = oneshot::channel();
    let mut registry = Registry::new();
    registry.register(Arc::new(GatedAdapter {
        started: Mutex::new(Some(started)),
        finish: Mutex::new(Some(signal)),
        report_cost,
    }));
    (registry, receive, finish)
}

async fn set_run_created_at(f: &Fixture, run: Uuid, created: &str) {
    sqlx::query("UPDATE heartbeat_runs SET created_at = ? WHERE id = ?")
        .bind(created)
        .bind(run.to_string())
        .execute(f.store.pool())
        .await
        .unwrap();
}

async fn run_created_at(f: &Fixture, run: Uuid) -> String {
    sqlx::query_scalar("SELECT created_at FROM heartbeat_runs WHERE id = ?")
        .bind(run.to_string())
        .fetch_one(f.store.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn an_unreadable_status_poll_does_not_cancel_healthy_execution() {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    let run = wake_issue(&f, issue).await;
    let (registry, started, finish) = gated_adapter(false);
    let store = f.store.clone();
    let agent = f.agent;
    let task =
        tokio::spawn(
            async move { heartbeat::run_once(&store, &registry, agent, None, None).await },
        );
    let token = tokio::time::timeout(TEST_TIMEOUT, started)
        .await
        .unwrap()
        .unwrap();
    let created = run_created_at(&f, run).await;
    set_run_created_at(&f, run, "unreadable").await;
    assert!(f.store.get_run(run).await.is_err());
    tokio::time::sleep(Duration::from_millis(1250)).await;
    set_run_created_at(&f, run, &created).await;
    assert!(
        !token.is_cancelled(),
        "a failed status read cancelled a healthy run"
    );
    finish.send(()).unwrap();
    let result = tokio::time::timeout(TEST_TIMEOUT, task)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(result.run.status, HeartbeatRunStatus::Succeeded);
}

async fn make_admission_unreadable(f: &Fixture) {
    sqlx::query(
        "CREATE TRIGGER unreadable_on_admission AFTER UPDATE OF tree_executor_boot_id ON heartbeat_runs
         WHEN NEW.tree_executor_boot_id IS NOT NULL BEGIN
           UPDATE heartbeat_runs SET created_at = 'unreadable' WHERE id = NEW.id;
         END",
    ).execute(f.store.pool()).await.unwrap();
}

async fn wait_for_unreadable_admission(f: &Fixture, run: Uuid) {
    tokio::time::timeout(TEST_TIMEOUT, async {
        while run_created_at(f, run).await != "unreadable" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_unreadable_status_delays_the_first_adapter_poll_until_readable() {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    let run = wake_issue(&f, issue).await;
    let created = run_created_at(&f, run).await;
    make_admission_unreadable(&f).await;
    let (registry, mut started, finish) = gated_adapter(false);
    let store = f.store.clone();
    let agent = f.agent;
    let task =
        tokio::spawn(
            async move { heartbeat::run_once(&store, &registry, agent, None, None).await },
        );
    wait_for_unreadable_admission(&f, run).await;
    let premature = tokio::time::timeout(Duration::from_millis(100), &mut started).await;
    set_run_created_at(&f, run, &created).await;
    assert!(
        premature.is_err(),
        "adapter did not wait for a readable state: {premature:?}"
    );
    tokio::time::timeout(TEST_TIMEOUT, started)
        .await
        .unwrap()
        .unwrap();
    finish.send(()).unwrap();
    let result = tokio::time::timeout(TEST_TIMEOUT, task)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(result.run.status, HeartbeatRunStatus::Succeeded);
}

#[tokio::test]
async fn shutdown_before_the_first_adapter_poll_settles_the_run() {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    let run = wake_issue(&f, issue).await;
    let created = run_created_at(&f, run).await;
    make_admission_unreadable(&f).await;
    let (registry, mut started, _finish) = gated_adapter(false);
    let shutdown = CancellationToken::new();
    let run_shutdown = shutdown.clone();
    let store = f.store.clone();
    let agent = f.agent;
    let task = tokio::spawn(async move {
        heartbeat::run_once_with_shutdown(&store, &registry, agent, None, None, None, &run_shutdown)
            .await
    });
    wait_for_unreadable_admission(&f, run).await;
    // Restore the fixture before settlement can access the only connection.
    let mut connection = f.store.pool().acquire().await.unwrap();
    shutdown.cancel();
    sqlx::query("UPDATE heartbeat_runs SET created_at = ? WHERE id = ?")
        .bind(created)
        .bind(run.to_string())
        .execute(&mut *connection)
        .await
        .unwrap();
    drop(connection);
    let result = tokio::time::timeout(TEST_TIMEOUT, task)
        .await
        .expect("a run stopped before adapter execution must settle")
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(started.try_recv().is_err());
    assert_eq!(result.run.status, HeartbeatRunStatus::Cancelled);
    assert_eq!(
        result.run.error.as_deref(),
        Some("interrupted by server shutdown")
    );
    assert!(!f.store.get_issue(issue).await.unwrap().is_locked());
}

#[tokio::test]
async fn failed_admission_settles_and_frees_the_checkout_without_another_dispatch_tick() {
    use tracing::instrument::WithSubscriber;

    struct SettlementLog(Arc<tokio::sync::Notify>);

    impl std::io::Write for SettlementLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if String::from_utf8_lossy(bytes).contains("first fixture settlement failed") {
                self.0.notify_one();
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    let run = wake_issue(&f, issue).await;
    sqlx::query(
        "CREATE TRIGGER refuse_admission BEFORE UPDATE OF tree_executor_boot_id ON heartbeat_runs
         WHEN NEW.tree_executor_boot_id IS NOT NULL
         BEGIN SELECT RAISE(ABORT, 'fixture admission write failed'); END",
    )
    .execute(f.store.pool())
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER refuse_settlement BEFORE UPDATE OF status ON heartbeat_runs
         WHEN OLD.status = 'running' AND NEW.status = 'failed'
         BEGIN SELECT RAISE(ABORT, 'first fixture settlement failed'); END",
    )
    .execute(f.store.pool())
    .await
    .unwrap();
    let first_failure = Arc::new(tokio::sync::Notify::new());
    let subscriber = tracing_subscriber::fmt()
        .with_writer({
            let first_failure = first_failure.clone();
            move || SettlementLog(first_failure.clone())
        })
        .finish();
    let (registry, mut started, _finish) = gated_adapter(false);
    let (outcome, ()) = tokio::time::timeout(TEST_TIMEOUT, async {
        tokio::join!(
            heartbeat::run_once(&f.store, &registry, f.agent, None, None)
                .with_subscriber(subscriber),
            async {
                first_failure.notified().await;
                sqlx::query("DROP TRIGGER refuse_settlement")
                    .execute(f.store.pool())
                    .await
                    .unwrap();
            },
        )
    })
    .await
    .expect("failed admission and first settlement failure must both be observed");
    let failure = outcome.unwrap_err();
    assert!(
        failure
            .to_string()
            .contains("fixture admission write failed")
    );
    assert!(matches!(
        started.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert_eq!(
        f.store.get_run(run).await.unwrap().status,
        HeartbeatRunStatus::Failed
    );
    assert!(!f.store.get_issue(issue).await.unwrap().is_locked());
    assert_ne!(wake_issue(&f, issue).await, run);
    assert!(f.store.claim_next_run(f.agent).await.unwrap().is_some());
}

#[tokio::test]
async fn failed_admission_with_a_committed_lease_keeps_the_fence_until_recovery() {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    let run = wake_issue(&f, issue).await;
    // Install the same durable state as a committed admission whose caller
    // saw an error. The next admission actually fails on that lease.
    sqlx::query(
        "CREATE TRIGGER previously_committed_admission AFTER UPDATE OF status ON heartbeat_runs
         WHEN NEW.status = 'running' BEGIN
           UPDATE heartbeat_runs SET tree_executor_boot_id = 'committed-executor',
             tree_executor_lease_until = CAST(unixepoch('subsec') * 1000 AS BIGINT) + 60000
           WHERE id = NEW.id;
         END",
    )
    .execute(f.store.pool())
    .await
    .unwrap();
    let (registry, mut started, _finish) = gated_adapter(false);
    let failure = tokio::time::timeout(
        TEST_TIMEOUT,
        heartbeat::run_once(&f.store, &registry, f.agent, None, None),
    )
    .await
    .expect("failed admission must return without starting the adapter")
    .unwrap_err();
    assert!(
        failure
            .to_string()
            .contains("cannot acquire executor ownership")
    );
    assert!(matches!(
        started.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert_eq!(
        f.store.get_run(run).await.unwrap().status,
        HeartbeatRunStatus::Running
    );
    assert_eq!(
        f.store.get_issue(issue).await.unwrap().checkout_run_id,
        Some(run)
    );
    assert_eq!(f.store.reap_stuck_runs(3660).await.unwrap(), 0);
    sqlx::query("UPDATE heartbeat_runs SET tree_executor_lease_until = 0 WHERE id = ?")
        .bind(run.to_string())
        .execute(f.store.pool())
        .await
        .unwrap();
    assert_eq!(f.store.reap_stuck_runs(3660).await.unwrap(), 1);
    assert!(!f.store.get_issue(issue).await.unwrap().is_locked());
}

#[tokio::test]
async fn run_once_stops_on_lease_loss_and_records_reported_cost_without_settling() {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    let run = wake_issue(&f, issue).await;
    let (registry, started, _finish) = gated_adapter(true);
    let store = f.store.clone();
    let agent = f.agent;
    let task =
        tokio::spawn(
            async move { heartbeat::run_once(&store, &registry, agent, None, None).await },
        );
    let token = tokio::time::timeout(TEST_TIMEOUT, started)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(TEST_TIMEOUT, async {
        while !f
            .store
            .list_run_events(run)
            .await
            .unwrap()
            .iter()
            .any(|e| e["eventType"] == "usage")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    sqlx::query("UPDATE heartbeat_runs SET tree_executor_lease_until = 0 WHERE id = ?")
        .bind(run.to_string())
        .execute(f.store.pool())
        .await
        .unwrap();
    let failure = tokio::time::timeout(Duration::from_secs(20), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(failure.to_string().contains("execution lease lost"));
    assert!(
        token.is_cancelled(),
        "run_once must signal the adapter when its lease is lost"
    );
    assert_eq!(
        f.store.get_run(run).await.unwrap().status,
        HeartbeatRunStatus::Running
    );
    assert_eq!(
        f.store.get_issue(issue).await.unwrap().checkout_run_id,
        Some(run)
    );
    let costs: Vec<(i64, String)> = sqlx::query_as(
        "SELECT amount_sub_cents, idempotency_key FROM cost_events WHERE heartbeat_run_id = ?",
    )
    .bind(run.to_string())
    .fetch_all(f.store.pool())
    .await
    .unwrap();
    assert_eq!(costs, vec![], "it is not over");
    assert_eq!(f.store.reap_stuck_runs(3660).await.unwrap(), 1);
    assert!(f.store.book_run(run).await.unwrap());
    let costs: Vec<(i64, String)> = sqlx::query_as(
        "SELECT amount_sub_cents, idempotency_key FROM cost_events WHERE heartbeat_run_id = ?",
    )
    .bind(run.to_string())
    .fetch_all(f.store.pool())
    .await
    .unwrap();
    assert_eq!(costs, [(250_000_000, format!("heartbeat:{run}:final"))]);
    assert!(!f.store.get_issue(issue).await.unwrap().is_locked());
}

#[tokio::test]
async fn run_once_recovers_after_one_failed_renewal() {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    let run = wake_issue(&f, issue).await;
    sqlx::query("CREATE TABLE renewal_failure (run_id TEXT PRIMARY KEY)")
        .execute(f.store.pool())
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_first_renewal BEFORE UPDATE OF tree_executor_lease_until ON heartbeat_runs
         WHEN OLD.tree_executor_lease_until IS NOT NULL AND NEW.tree_executor_lease_until IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM renewal_failure WHERE run_id = NEW.id) BEGIN
           INSERT INTO renewal_failure (run_id) VALUES (NEW.id);
           SELECT RAISE(FAIL, 'first fixture renewal failed');
         END",
    ).execute(f.store.pool()).await.unwrap();
    let (registry, started, finish) = gated_adapter(false);
    let store = f.store.clone();
    let agent = f.agent;
    let task =
        tokio::spawn(
            async move { heartbeat::run_once(&store, &registry, agent, None, None).await },
        );
    let token = tokio::time::timeout(TEST_TIMEOUT, started)
        .await
        .unwrap()
        .unwrap();
    let deadline = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT tree_executor_lease_until FROM heartbeat_runs WHERE id = ?",
        )
        .bind(run.to_string())
        .fetch_one(f.store.pool())
        .await
        .unwrap()
    };
    let initial = deadline().await;
    tokio::time::timeout(Duration::from_secs(16), async {
        loop {
            let failures: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM renewal_failure")
                .fetch_one(f.store.pool())
                .await
                .unwrap();
            if failures == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the first renewal never failed");
    assert_eq!(deadline().await, initial);
    assert!(!token.is_cancelled());
    tokio::time::timeout(Duration::from_secs(16), async {
        while deadline().await == initial {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the next renewal never restored the lease");
    assert!(!token.is_cancelled());
    finish.send(()).unwrap();
    let result = tokio::time::timeout(TEST_TIMEOUT, task)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(result.run.status, HeartbeatRunStatus::Succeeded);
    assert!(!f.store.get_issue(issue).await.unwrap().is_locked());
}

#[tokio::test]
async fn pause_route_interrupts_the_live_adapter_and_release_resumes_once() {
    let f = Fixture::new(false).await;
    let root = f.issue(None, IssueStatus::Todo, false).await;
    let child = f.issue(Some(root), IssueStatus::InProgress, true).await;
    let (run_id, token, runner) = start_waiting_adapter(&f, child).await;
    let hold = f.hold(root, "pause", StatusCode::CREATED).await;
    assert!(
        token.is_cancelled(),
        "route must signal the registered executor"
    );
    let result = tokio::time::timeout(TEST_TIMEOUT, runner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.run.id, run_id);
    assert_eq!(result.run.status, HeartbeatRunStatus::Cancelled);
    assert_eq!(
        f.store.get_issue(child).await.unwrap().status,
        IssueStatus::InProgress
    );
    let id = hold["hold"]["id"].as_str().unwrap();
    let (status, released) = f
        .post(
            &format!("/api/issues/{root}/tree-holds/{id}/release"),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{released}");
    let resumed = f.store.claim_next_run(f.agent).await.unwrap().unwrap();
    assert_eq!(resumed.issue_id, Some(child));
    assert_ne!(resumed.id, run_id);
    assert!(f.store.claim_next_run(f.agent).await.unwrap().is_none());
}

async fn create_cancel_decision(f: &Fixture, issue: Uuid, origin_run: Uuid) -> Value {
    let token = mint_run_token(
        RUN_SECRET.as_bytes(),
        "default",
        f.agent,
        f.company,
        origin_run,
        "operator",
    );
    f.store
        .set_run_token(
            origin_run,
            &sha256_hex(&token),
            paperclip_domain::now() + time::Duration::hours(1),
        )
        .await
        .unwrap();
    let (status, decision) = f.send(
        "POST",
        &format!("/api/companies/{}/decisions", f.company),
        Some(&token),
        Some(json!({
            "title": "Cancel tree?",
            "body": "Work is obsolete.",
            "options": [{"id": "cancel", "label": "Cancel", "style": "destructive", "effects": [{
                "type": "cancel_issue_tree", "targetIssueId": issue, "staleness": "strict", "reasonComment": "Obsolete"
            }]}]
        })),
    ).await;
    assert_eq!(status, StatusCode::CREATED, "{decision}");
    decision
}

#[tokio::test]
async fn decision_cancel_route_signals_the_live_origin_executor() {
    let f = Fixture::new(false).await;
    let root = f.issue(None, IssueStatus::Todo, true).await;
    let origin = f.issue(Some(root), IssueStatus::Todo, true).await;
    let (run, token, runner) = start_waiting_adapter(&f, origin).await;
    let decision = create_cancel_decision(&f, root, run).await;
    let id = decision["id"].as_str().unwrap();
    let (status, outcome) = f
        .post(
            &format!("/api/decisions/{id}/decide"),
            json!({"optionId": "cancel"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{outcome}");
    assert_eq!(outcome["executionStatus"], "succeeded", "{outcome}");
    assert!(
        token.is_cancelled(),
        "decision route must signal the registered origin executor"
    );
    let stopped = tokio::time::timeout(TEST_TIMEOUT, runner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stopped.run.status, HeartbeatRunStatus::Cancelled);
    assert!(!f.store.get_issue(origin).await.unwrap().is_locked());
}

#[tokio::test]
async fn decision_cancel_committed_elsewhere_stops_through_the_status_watch() {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    let (run, token, runner) = start_waiting_adapter(&f, issue).await;
    let decision = create_cancel_decision(&f, issue, run).await;
    let id = decision["id"].as_str().unwrap().parse().unwrap();
    let stamp = decision["targetSnapshots"][issue.to_string()]["updatedAt"]
        .as_str()
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER require_execution_fence BEFORE INSERT ON issue_comments
         WHEN (SELECT execution_run_id FROM issues WHERE id = NEW.issue_id) IS NULL
         BEGIN SELECT RAISE(ABORT, 'lease must fence checkout until settlement'); END",
    )
    .execute(f.store.pool())
    .await
    .unwrap();
    // The store call can only publish the stop through the durable run row.
    f.store
        .execute_decision_cancel_tree_effect(
            id,
            0,
            f.company,
            issue,
            Some(&[]),
            "Obsolete",
            "operator",
            run,
            Some(stamp),
            "fixture-remote-stop",
            &json!({}),
        )
        .await
        .unwrap();
    assert_eq!(
        f.store.get_run(run).await.unwrap().status,
        HeartbeatRunStatus::Cancelled
    );
    let stopped = tokio::time::timeout(TEST_TIMEOUT, runner)
        .await
        .unwrap()
        .unwrap();
    assert!(token.is_cancelled());
    assert_eq!(stopped.run.status, HeartbeatRunStatus::Cancelled);
    assert!(!f.store.get_issue(issue).await.unwrap().is_locked());
}

#[tokio::test]
async fn patch_to_cancelled_stops_the_active_executor_on_the_target_only() {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    let child = f.issue(Some(issue), IssueStatus::Todo, true).await;
    let (run, token, runner) = start_waiting_adapter(&f, issue).await;
    let child_run = wake_issue(&f, child).await;
    let (status, updated) = f
        .send(
            "PATCH",
            &format!("/api/issues/{issue}"),
            None,
            Some(json!({"status": "cancelled"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["status"], "cancelled");
    assert!(
        token.is_cancelled(),
        "issue PATCH must signal the active executor"
    );
    let stopped = tokio::time::timeout(TEST_TIMEOUT, runner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stopped.run.id, run);
    assert_eq!(stopped.run.status, HeartbeatRunStatus::Cancelled);
    assert_eq!(
        f.store.get_issue(child).await.unwrap().status,
        IssueStatus::Todo
    );
    assert_eq!(
        f.store.get_run(child_run).await.unwrap().status,
        HeartbeatRunStatus::Queued
    );
}

#[tokio::test]
async fn patch_to_cancelled_and_reassigned_stops_the_previous_assignees_released_run() {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    let (run, token, runner) = start_waiting_adapter(&f, issue).await;
    f.store.release_issue(issue, run).await.unwrap();
    let (status, updated) = f
        .send(
            "PATCH",
            &format!("/api/issues/{issue}"),
            None,
            Some(json!({"status": "cancelled", "assigneeUserId": "operator"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["assigneeUserId"], "operator");
    assert!(
        token.is_cancelled(),
        "cancelling and reassigning together must stop the prior executor"
    );
    let stopped = tokio::time::timeout(TEST_TIMEOUT, runner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stopped.run.status, HeartbeatRunStatus::Cancelled);
}

#[tokio::test]
async fn durable_cancel_stops_a_live_adapter_without_a_process_local_signal() {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    let (run_id, token, runner) = start_waiting_adapter(&f, issue).await;
    // Invoke the store directly to simulate another server committing the
    // cancellation. Only the executor's durable status watch can see it.
    f.store
        .create_issue_tree_hold(
            f.company,
            issue,
            TreeMode::Cancel,
            HoldOptions::default(),
            &TreeControlActor {
                user_id: "operator".into(),
                instance_admin: true,
            },
        )
        .await
        .unwrap();
    let result = tokio::time::timeout(TEST_TIMEOUT, runner)
        .await
        .unwrap()
        .unwrap();
    assert!(token.is_cancelled());
    assert_eq!(result.run.id, run_id);
    assert_eq!(result.run.status, HeartbeatRunStatus::Cancelled);
    assert_eq!(
        f.store.get_issue(issue).await.unwrap().status,
        IssueStatus::Cancelled
    );
}

async fn non_admin_board(f: &Fixture) -> Uuid {
    let user = f
        .store
        .create_user("Board user", "phase44-board@example.test", None)
        .await
        .unwrap();
    f.store
        .ensure_membership(f.company, "user", &user.id.to_string(), Some("member"))
        .await
        .unwrap();
    f.store
        .create_board_key(
            user.id,
            Some(f.company),
            "phase44 fixture",
            &hash_agent_key(BOARD_KEY),
            None,
            None,
            None,
        )
        .await
        .unwrap();
    user.id
}

async fn set_creator(f: &Fixture, issue: Uuid, user: Option<Uuid>) {
    sqlx::query("UPDATE issues SET created_by_user_id = ? WHERE id = ?")
        .bind(user.map(|id| id.to_string()))
        .bind(issue.to_string())
        .execute(f.store.pool())
        .await
        .unwrap();
}

async fn mark_private(f: &Fixture, issue: Uuid) {
    sqlx::query("UPDATE issues SET visibility = 'private' WHERE id = ?")
        .bind(issue.to_string())
        .execute(f.store.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn hold_history_and_issue_activity_redact_private_tree_references() {
    let f = Fixture::new(false).await;
    non_admin_board(&f).await;
    let root = f.issue(None, IssueStatus::Todo, true).await;
    let hidden = f.issue(Some(root), IssueStatus::Todo, true).await;
    let visible = f.issue(Some(root), IssueStatus::Todo, true).await;
    mark_private(&f, hidden).await;
    let cancel = f.hold(root, "cancel", StatusCode::CREATED).await;
    let restore = f.hold(root, "restore", StatusCode::OK).await;
    let hold_id = restore["hold"]["id"].as_str().unwrap();
    let history = format!("/api/issues/{root}/tree-holds");
    let activity = format!("/api/issues/{root}/activity");
    let mut disclosures = Vec::new();
    for path in [
        history.clone(),
        format!("{history}?includeMembers=true"),
        format!("{history}/{hold_id}"),
        activity,
    ] {
        let (status, response) = f.send("GET", &path, Some(BOARD_KEY), None).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let wire = response.to_string();
        assert!(wire.contains(&visible.to_string()), "{path}: {response}");
        assert!(
            wire.contains(cancel["hold"]["id"].as_str().unwrap()),
            "{path}: {response}"
        );
        if wire.contains(&hidden.to_string()) {
            disclosures.push(path);
        }
    }

    let outside = f.issue(None, IssueStatus::Todo, true).await;
    let private_pause = f.hold(outside, "pause", StatusCode::CREATED).await;
    mark_private(&f, outside).await;
    f.move_issue(visible, outside).await;
    let local_pause = f.hold(visible, "pause", StatusCode::CREATED).await;
    let wake = format!("/api/agents/{}/wakeup", f.agent);
    assert_eq!(
        f.post(&wake, json!({"issueId": visible})).await.0,
        StatusCode::CONFLICT
    );
    let local_id = local_pause["hold"]["id"].as_str().unwrap();
    assert_eq!(
        f.post(
            &format!("/api/issues/{visible}/tree-holds/{local_id}/release"),
            json!({})
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        f.post(&wake, json!({"issueId": visible})).await.0,
        StatusCode::CONFLICT
    );
    let (status, response) = f
        .send(
            "GET",
            &format!("/api/issues/{visible}/activity"),
            Some(BOARD_KEY),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let wire = response.to_string();
    assert!(wire.contains(local_id), "{response}");
    assert!(
        wire.contains("issue.tree_hold_wakeup_deferred"),
        "{response}"
    );
    if wire.contains(private_pause["hold"]["id"].as_str().unwrap())
        || wire.contains(&outside.to_string())
    {
        disclosures.push(format!("/api/issues/{visible}/activity"));
    }
    assert!(
        disclosures.is_empty(),
        "private tree references in {disclosures:?}"
    );
}

#[tokio::test]
async fn wake_and_checkout_conflicts_disclose_only_readable_pause_roots() {
    let f = Fixture::new(false).await;
    non_admin_board(&f).await;
    let root = f.issue(None, IssueStatus::Todo, false).await;
    let child = f.issue(None, IssueStatus::Todo, true).await;
    let wake = format!("/api/agents/{}/wakeup", f.agent);
    let checkout = format!("/api/issues/{child}/checkout");
    let (status, queued) = f.post(&wake, json!({"issueId": child})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    let pause = f.hold(root, "pause", StatusCode::CREATED).await;
    f.move_issue(child, root).await;
    mark_private(&f, root).await;
    let mut disclosures = Vec::new();
    for (path, input) in [
        (&wake, json!({"issueId": child})),
        (&checkout, json!({})),
        (&checkout, json!({"runId": queued["id"]})),
    ] {
        let (status, full) = f.post(path, input.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{full}");
        assert_eq!(full["code"], "issue_paused");
        assert_eq!(full["details"]["holdId"], pause["hold"]["id"]);
        assert_eq!(full["details"]["rootIssueId"], json!(root));
        let (status, restricted) = f.send("POST", path, Some(BOARD_KEY), Some(input)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{restricted}");
        assert_eq!(restricted["code"], full["code"]);
        assert_eq!(restricted["details"]["issueId"], json!(child));
        assert_eq!(restricted["details"]["mode"], "pause");
        let wire = restricted.to_string();
        if wire.contains(&root.to_string()) || wire.contains(pause["hold"]["id"].as_str().unwrap())
        {
            disclosures.push((path, restricted));
        } else {
            assert_eq!(
                restricted["error"],
                format!("Issue {child} is paused by a subtree hold")
            );
        }
    }
    assert!(
        disclosures.is_empty(),
        "private pause references in {disclosures:?}"
    );
}

#[tokio::test]
async fn tree_cancel_expires_a_stale_card_after_the_proposal_sweep() {
    let f = Fixture::new(false).await;
    let root = f.issue(None, IssueStatus::Todo, true).await;
    let (_, origin) = f
        .post(
            &format!("/api/agents/{}/wakeup", f.agent),
            json!({"issueId": root}),
        )
        .await;
    let interaction = Uuid::new_v4();
    let proposal = Uuid::new_v4();
    let stamp = "2000-01-01T00:00:00Z";
    sqlx::query(
        "INSERT INTO issue_thread_interactions (id, company_id, issue_id, kind, payload, created_at, updated_at)
         VALUES (?, ?, ?, 'request_confirmation', ?, ?, ?)",
    )
    .bind(interaction.to_string()).bind(f.company.to_string()).bind(root.to_string())
    .bind(json!({"secretProposal": {"proposalId": proposal}}).to_string())
    .bind(stamp).bind(stamp).execute(f.store.pool()).await.unwrap();
    sqlx::query(
        "INSERT INTO company_secret_proposals (id, company_id, kind, proposed_name, proposed_key,
         justification, value_ciphertext, proposed_by_agent_id, origin_run_id, interaction_id,
         expires_at, created_at, updated_at)
         VALUES (?, ?, 'secret', 'fixture/name', 'fixture/key', 'fixture', 'sealed test fixture', ?, ?, ?, ?, ?, ?)",
    )
    .bind(proposal.to_string()).bind(f.company.to_string()).bind(f.agent.to_string())
    .bind(origin["id"].as_str().unwrap()).bind(interaction.to_string())
    .bind(stamp).bind(stamp).bind(stamp).execute(f.store.pool()).await.unwrap();
    let (status, response) = f
        .send(
            "GET",
            &format!("/api/companies/{}/secret-proposals", f.company),
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let expired = f
        .store
        .get_secret_proposal(f.company, proposal)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(expired.status, "expired");
    assert!(expired.value_ciphertext.is_none());
    let card_status = || async {
        sqlx::query_scalar::<_, String>("SELECT status FROM issue_thread_interactions WHERE id = ?")
            .bind(interaction.to_string())
            .fetch_one(f.store.pool())
            .await
            .unwrap()
    };
    assert_eq!(card_status().await, "pending");
    f.hold(root, "cancel", StatusCode::CREATED).await;
    assert_eq!(card_status().await, "expired");
    let preserved = f
        .store
        .get_secret_proposal(f.company, proposal)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(preserved.status, expired.status);
    assert_eq!(preserved.resolution_reason, expired.resolution_reason);
    assert_eq!(preserved.updated_at, expired.updated_at);
    assert_eq!(
        f.store.get_issue(root).await.unwrap().status,
        IssueStatus::Cancelled
    );
}

#[tokio::test]
async fn private_current_member_refuses_preview_and_mutation_without_side_effects() {
    let f = Fixture::new(false).await;
    non_admin_board(&f).await;
    let root = f.issue(None, IssueStatus::Todo, true).await;
    let hidden = f.issue(Some(root), IssueStatus::Todo, true).await;
    mark_private(&f, hidden).await;
    let existing = f.hold(root, "pause", StatusCode::CREATED).await;
    let existing_id = existing["hold"]["id"].as_str().unwrap();
    for (suffix, body) in [
        ("tree-control/preview".to_owned(), json!({"mode": "pause"})),
        ("tree-holds".to_owned(), json!({"mode": "cancel"})),
    ] {
        let (status, error) = f
            .send(
                "POST",
                &format!("/api/issues/{root}/{suffix}"),
                Some(BOARD_KEY),
                Some(body),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{suffix} returned {error}");
        let message = error.to_string();
        assert!(!message.contains(&hidden.to_string()));
        assert!(!message.contains("Issue tree route fixture"));
    }
    assert_eq!(
        f.store.get_issue(hidden).await.unwrap().status,
        IssueStatus::Todo
    );
    assert_eq!(
        f.store
            .list_issue_tree_holds(f.company, root, None, None, true)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        f.store
            .active_issue_tree_pause(f.company, root)
            .await
            .unwrap()
            .is_some()
    );
    let audits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM activity_log WHERE action = 'issue.tree_control_previewed'",
    )
    .fetch_one(f.store.pool())
    .await
    .unwrap();
    assert_eq!(audits, 0);
    release_without(&f, root, existing_id, hidden).await;
}

/// Whoever may read the root lifts the hold, and hears nothing of what
/// else it held.
async fn release_without(f: &Fixture, root: Uuid, hold: &str, hidden: Uuid) {
    let path = format!("/api/issues/{root}/tree-holds/{hold}/release");
    let (status, released) = f
        .send("POST", &path, Some(BOARD_KEY), Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::OK, "{released}");
    assert!(!released.to_string().contains(&hidden.to_string()));
    let pause = f.store.active_issue_tree_pause(f.company, root).await;
    assert!(pause.unwrap().is_none());
}

#[tokio::test]
async fn private_moved_out_snapshot_member_is_filtered_and_blocks_resume() {
    let f = Fixture::new(false).await;
    non_admin_board(&f).await;
    let root = f.issue(None, IssueStatus::Todo, true).await;
    let hidden = f.issue(Some(root), IssueStatus::Todo, false).await;
    let other = f.issue(None, IssueStatus::Todo, false).await;
    let existing = f.hold(root, "pause", StatusCode::CREATED).await;
    let existing_id = existing["hold"]["id"].as_str().unwrap();
    f.move_issue(hidden, other).await;
    mark_private(&f, hidden).await;
    let base = format!("/api/issues/{root}/tree-holds");
    for suffix in [
        format!("{base}?includeMembers=true"),
        format!("{base}/{existing_id}"),
    ] {
        let (status, value) = f.send("GET", &suffix, Some(BOARD_KEY), None).await;
        assert_eq!(status, StatusCode::OK);
        let hold = if value.is_array() { &value[0] } else { &value };
        let members = hold["members"].as_array().unwrap();
        assert_eq!(members.len(), 1, "{value}");
        assert_eq!(members[0]["issueId"], json!(root));
    }
    for (path, body) in [
        (base, json!({"mode": "resume"})),
        (
            format!("/api/issues/{root}/tree-control/preview"),
            json!({"mode": "resume"}),
        ),
    ] {
        let (status, value) = f.send("POST", &path, Some(BOARD_KEY), Some(body)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{value}");
    }
    assert!(
        f.store
            .active_issue_tree_pause(f.company, root)
            .await
            .unwrap()
            .is_some()
    );
    release_without(&f, root, existing_id, hidden).await;
}

#[tokio::test]
async fn state_does_not_expose_a_pause_rooted_at_an_unreadable_ancestor() {
    let f = Fixture::new(false).await;
    let user = non_admin_board(&f).await;
    let root = f.issue(None, IssueStatus::Todo, false).await;
    let child = f.issue(Some(root), IssueStatus::Todo, false).await;
    mark_private(&f, root).await;
    f.post(
        &format!("/api/issues/{root}/tree-holds"),
        json!({"mode": "pause", "reason": "private fixture reason"}),
    )
    .await;
    let state = format!("/api/issues/{child}/tree-control/state");
    // Work under a private task is hidden with it.
    let (status, _) = f.send("GET", &state, Some(BOARD_KEY), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Its own creator may open it, and still learns nothing above it.
    set_creator(&f, child, Some(user)).await;
    let (status, value) = f.send("GET", &state, Some(BOARD_KEY), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value, json!({"activePauseHold": {"mode": "pause"}}));
}

#[tokio::test]
async fn private_project_and_issue_principals_use_the_root_readability_rule() {
    let f = Fixture::new(false).await;
    let user = non_admin_board(&f).await;
    let root = f.issue(None, IssueStatus::Todo, false).await;
    let child = f.issue(Some(root), IssueStatus::Todo, false).await;
    let project = f
        .store
        .create_project(f.company, None, "Private fixture", None)
        .await
        .unwrap();
    sqlx::query("UPDATE projects SET visibility = 'private' WHERE id = ?")
        .bind(project.id.to_string())
        .execute(f.store.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE issues SET project_id = ?, visibility = 'private' WHERE id = ?")
        .bind(project.id.to_string())
        .bind(child.to_string())
        .execute(f.store.pool())
        .await
        .unwrap();
    let child_path = format!("/api/issues/{child}/tree-control/preview");
    let root_path = format!("/api/issues/{root}/tree-control/preview");
    let body = json!({"mode": "pause"});
    assert_eq!(
        f.send("POST", &child_path, Some(BOARD_KEY), Some(body.clone()))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        f.send("POST", &root_path, Some(BOARD_KEY), Some(body.clone()))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    // Either is enough: having created the task, or project membership.
    for by_membership in [false, true] {
        if by_membership {
            set_creator(&f, child, None).await;
            f.store
                .insert_project_access_member(f.company, project.id, "user", &user.to_string())
                .await
                .unwrap();
        } else {
            set_creator(&f, child, Some(user)).await;
        }
        for path in [&child_path, &root_path] {
            let (status, value) = f
                .send("POST", path, Some(BOARD_KEY), Some(body.clone()))
                .await;
            assert_eq!(status, StatusCode::OK, "{by_membership}: {value}");
        }
    }
}

struct PromptAdapter(Mutex<Option<oneshot::Sender<String>>>);

#[async_trait::async_trait]
impl Adapter for PromptAdapter {
    fn type_id(&self) -> &str {
        "process"
    }

    async fn probe(&self, _ctx: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        panic!("tree control does not probe the adapter")
    }

    async fn execute(
        &self,
        ctx: &ExecCtx,
        _events: mpsc::Sender<AdapterEvent>,
    ) -> Result<ExecResult, AdapterError> {
        if let Some(sender) = self.0.lock().unwrap().take() {
            sender.send(ctx.prompt.clone()).unwrap();
        }
        Ok(ExecResult {
            exit_code: Some(0),
            ..ExecResult::default()
        })
    }
}

#[tokio::test]
async fn paused_adapter_receives_verified_comment_without_task_description() {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    sqlx::query(
        "UPDATE issues SET description = 'Full unpaused task instructions fixture' WHERE id = ?",
    )
    .bind(issue.to_string())
    .execute(f.store.pool())
    .await
    .unwrap();
    f.hold(issue, "pause", StatusCode::CREATED).await;
    let (_, comment) = f
        .post(
            &format!("/api/issues/{issue}/comments"),
            json!({"body": "Verified comment text fixture"}),
        )
        .await;
    let (status, queued) = f
        .post(
            &format!("/api/agents/{}/wakeup", f.agent),
            json!({"issueId": issue, "commentId": comment["id"]}),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    let (prompt_tx, prompt_rx) = oneshot::channel();
    let mut registry = Registry::new();
    registry.register(Arc::new(PromptAdapter(Mutex::new(Some(prompt_tx)))));
    let outcome = heartbeat::run_once(&f.store, &registry, f.agent, None, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.run.status, HeartbeatRunStatus::Succeeded);
    let prompt = prompt_rx.await.unwrap();
    assert!(prompt.contains("Verified comment text fixture"), "{prompt}");
    assert!(
        !prompt.contains("Full unpaused task instructions fixture"),
        "{prompt}"
    );
    assert!(prompt.contains("Issue tree route fixture"), "{prompt}");
    // It heard only that, so that the next one is told the rest.
    let told_at: Option<String> =
        sqlx::query_scalar("SELECT told_at FROM heartbeat_runs WHERE id = ?")
            .bind(outcome.run.id.to_string())
            .fetch_one(f.store.pool())
            .await
            .unwrap();
    assert_eq!(told_at, None);
}

#[tokio::test]
async fn heartbeat_settles_result_wake_and_checkout_together() {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    let queued = heartbeat::wake(
        &f.store,
        f.company,
        f.agent,
        Some(issue),
        "assignment",
        &json!({}),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let mut registry = Registry::new();
    registry.register(Arc::new(PromptAdapter(Mutex::new(None))));
    let outcome = heartbeat::run_once(&f.store, &registry, f.agent, None, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.run.status, HeartbeatRunStatus::Succeeded);
    let status: (i64, String) = sqlx::query_as(
        "SELECT CASE WHEN r.tree_executor_boot_id IS NULL THEN 0 ELSE 1 END, w.status FROM heartbeat_runs r JOIN agent_wakeup_requests w ON r.wakeup_request_id = w.id WHERE r.id = ?",
    ).bind(queued.id.to_string()).fetch_one(f.store.pool()).await.unwrap();
    assert_eq!(status, (0, "completed".into()));
    assert!(!f.store.get_issue(issue).await.unwrap().is_locked());
    let pause = f.hold(issue, "pause", StatusCode::CREATED).await;
    let hold_id = pause["hold"]["id"].as_str().unwrap();
    assert_eq!(
        f.post(
            &format!("/api/issues/{issue}/tree-holds/{hold_id}/release"),
            json!({})
        )
        .await
        .0,
        StatusCode::OK
    );
    assert!(f.store.claim_next_run(f.agent).await.unwrap().is_none());
}

#[tokio::test]
async fn heartbeat_renews_a_cancelled_run_during_settlement_retries() {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    let (run, _, runner) = start_waiting_adapter(&f, issue).await;
    sqlx::query("CREATE TABLE phase44_ack_gate (allowed INTEGER NOT NULL)")
        .execute(f.store.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO phase44_ack_gate VALUES (0)")
        .execute(f.store.pool())
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER phase44_fail_release BEFORE UPDATE OF checkout_run_id ON issues \
         WHEN OLD.checkout_run_id IS NOT NULL AND NEW.checkout_run_id IS NULL \
         AND (SELECT allowed FROM phase44_ack_gate) = 0 \
         BEGIN SELECT RAISE(ABORT, 'checkout release temporarily unavailable'); END",
    )
    .execute(f.store.pool())
    .await
    .unwrap();
    let lease = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT tree_executor_lease_until FROM heartbeat_runs WHERE id = ?",
        )
        .bind(run.to_string())
        .fetch_one(f.store.pool())
    };
    let expiry = lease().await.unwrap();
    let hold = f.hold(issue, "pause", StatusCode::CREATED).await;
    let hold_id = hold["hold"]["id"].as_str().unwrap();
    assert_eq!(
        f.post(
            &format!("/api/issues/{issue}/tree-holds/{hold_id}/release"),
            json!({})
        )
        .await
        .0,
        StatusCode::OK
    );
    tokio::time::timeout(Duration::from_secs(15), async {
        while lease().await.unwrap() <= expiry {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the cancelled run did not renew during checkout release retries");
    assert!(
        !runner.is_finished(),
        "settlement completed while checkout release was failing"
    );
    assert_eq!(
        f.store.get_issue(issue).await.unwrap().checkout_run_id,
        Some(run)
    );
    assert!(f.store.claim_next_run(f.agent).await.unwrap().is_none());
    sqlx::query("UPDATE phase44_ack_gate SET allowed = 1")
        .execute(f.store.pool())
        .await
        .unwrap();
    let outcome = tokio::time::timeout(TEST_TIMEOUT, runner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.run.status, HeartbeatRunStatus::Cancelled);
    assert_eq!(
        f.store
            .claim_next_run(f.agent)
            .await
            .unwrap()
            .unwrap()
            .issue_id,
        Some(issue)
    );
}

#[tokio::test]
async fn a_cancelled_process_adapter_does_not_attempt_spawn() {
    let adapter = paperclip_adapters::ProcessAdapter::new(
        json!({"command": "phase44-nonexistent-executable-fixture"}),
    )
    .unwrap();
    assert_cancelled_before_spawn(&adapter).await;
}

#[tokio::test]
async fn a_cancelled_vendor_cli_does_not_attempt_spawn() {
    let adapter = Registry::new()
        .from_config(
            "claude_local",
            json!({"command": "phase44-nonexistent-executable-fixture"}),
        )
        .unwrap();
    assert_cancelled_before_spawn(adapter.as_ref()).await;
}

#[tokio::test]
async fn a_cancelled_acp_adapter_does_not_attempt_spawn() {
    let adapter = Registry::new()
        .from_config(
            "claude_local",
            json!({"engine": "acp", "acpCommand": "phase44-nonexistent-executable-fixture"}),
        )
        .unwrap();
    assert_cancelled_before_spawn(adapter.as_ref()).await;
}

async fn assert_cancelled_before_spawn(adapter: &dyn Adapter) {
    let ctx = ExecCtx::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        json!({}),
        Default::default(),
    );
    let (events, mut observed) = mpsc::channel(4);
    ctx.cancellation.cancel();
    let result = adapter.execute(&ctx, events).await;
    assert!(matches!(result, Err(AdapterError::Cancelled)), "{result:?}");
    assert!(observed.recv().await.is_none());
}

struct PauseBeforeSpawnAdapter {
    store: Store,
    issue: Uuid,
    result: Mutex<Option<oneshot::Sender<bool>>>,
}

#[async_trait::async_trait]
impl Adapter for PauseBeforeSpawnAdapter {
    fn type_id(&self) -> &str {
        "process"
    }

    async fn probe(&self, _ctx: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        panic!("tree control does not probe the adapter")
    }

    async fn execute(
        &self,
        ctx: &ExecCtx,
        events: mpsc::Sender<AdapterEvent>,
    ) -> Result<ExecResult, AdapterError> {
        // Store-only mutation intentionally bypasses the local token registry,
        // like a pause accepted by a different server.
        self.store
            .create_issue_tree_hold(
                ctx.company_id,
                self.issue,
                TreeMode::Pause,
                HoldOptions::default(),
                &TreeControlActor {
                    user_id: "remote-board".into(),
                    instance_admin: true,
                },
            )
            .await
            .unwrap();
        let adapter = paperclip_adapters::ProcessAdapter::new(
            json!({"command": "phase44-nonexistent-executable-fixture"}),
        )
        .unwrap();
        let result = adapter.execute(ctx, events).await;
        self.result
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(matches!(result, Err(AdapterError::Cancelled)))
            .unwrap();
        result
    }
}

#[tokio::test]
async fn a_durable_pause_after_admission_prevents_local_spawn() {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    heartbeat::wake(
        &f.store,
        f.company,
        f.agent,
        Some(issue),
        "assignment",
        &json!({}),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let (tx, rx) = oneshot::channel();
    let mut registry = Registry::new();
    registry.register(Arc::new(PauseBeforeSpawnAdapter {
        store: f.store.clone(),
        issue,
        result: Mutex::new(Some(tx)),
    }));
    let outcome = heartbeat::run_once(&f.store, &registry, f.agent, None, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.run.status, HeartbeatRunStatus::Cancelled);
    assert!(
        rx.await.unwrap(),
        "adapter attempted to spawn after a durable pause won"
    );
}

enum LateSpawnChange {
    Move { issue: Uuid, parent: Uuid },
    DeleteComment(Uuid),
    Release { issue: Uuid, hold: Uuid },
    CancelRun { db: String },
}

struct LateSpawnAdapter {
    store: Store,
    change: LateSpawnChange,
    rejected: Mutex<Option<oneshot::Sender<bool>>>,
}

#[async_trait::async_trait]
impl Adapter for LateSpawnAdapter {
    fn type_id(&self) -> &str {
        "process"
    }

    async fn probe(&self, _ctx: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        panic!("unexpected probe")
    }

    async fn execute(
        &self,
        ctx: &ExecCtx,
        events: mpsc::Sender<AdapterEvent>,
    ) -> Result<ExecResult, AdapterError> {
        match &self.change {
            LateSpawnChange::Move { issue, parent } => {
                sqlx::query("UPDATE issues SET parent_id = ? WHERE id = ?")
                    .bind(parent.to_string())
                    .bind(issue.to_string())
                    .execute(self.store.pool())
                    .await
                    .unwrap();
            }
            LateSpawnChange::DeleteComment(comment) => {
                assert!(ctx.prompt.contains("Reply with the fixture detail"));
                self.store
                    .soft_delete_comment(*comment, None, Some("fixture"))
                    .await
                    .unwrap();
            }
            LateSpawnChange::Release { issue, hold } => {
                self.store
                    .release_issue_tree_hold(
                        ctx.company_id,
                        *issue,
                        *hold,
                        HoldOptions::default(),
                        &TreeControlActor {
                            user_id: "fixture".into(),
                            instance_admin: true,
                        },
                    )
                    .await
                    .unwrap();
            }
            LateSpawnChange::CancelRun { db } => {
                request_remote_cancel(
                    db,
                    ctx.run_id,
                    "remote_company_run_cancellation_prevents_local_spawn",
                )
                .await;
            }
        }
        // Store writes in the same polling turn do not signal the local
        // token. Only the spawn transaction can reject this attempt.
        assert!(!ctx.cancellation.is_cancelled());
        let config = if matches!(self.change, LateSpawnChange::Release { .. }) {
            json!({"command": "/bin/sh", "args": ["-c", "cat; echo phase44-reply-invoked"]})
        } else {
            json!({"command": "phase44-nonexistent-executable-fixture"})
        };
        let result = paperclip_adapters::ProcessAdapter::new(config)
            .unwrap()
            .execute(ctx, events)
            .await;
        self.rejected
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(matches!(result, Err(AdapterError::Cancelled)))
            .unwrap();
        result
    }
}

async fn late_spawn(f: &Fixture, change: LateSpawnChange) -> RunOutcome {
    let expect_rejection = !matches!(change, LateSpawnChange::Release { .. });
    let (tx, rx) = oneshot::channel();
    let mut registry = Registry::new();
    registry.register(Arc::new(LateSpawnAdapter {
        store: f.store.clone(),
        change,
        rejected: Mutex::new(Some(tx)),
    }));
    let outcome = tokio::time::timeout(
        TEST_TIMEOUT,
        heartbeat::run_once(&f.store, &registry, f.agent, None, None),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert_eq!(
        rx.await.unwrap(),
        expect_rejection,
        "unexpected local spawn admission"
    );
    outcome
}

#[tokio::test]
async fn move_into_a_pause_after_admission_prevents_spawn_and_preserves_resume() {
    let f = Fixture::new(false).await;
    let parent = f.issue(None, IssueStatus::Backlog, false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    let pause = f.hold(parent, "pause", StatusCode::CREATED).await;
    assert_eq!(
        f.post(
            &format!("/api/agents/{}/wakeup", f.agent),
            json!({"issueId": issue})
        )
        .await
        .0,
        StatusCode::ACCEPTED
    );
    let outcome = late_spawn(&f, LateSpawnChange::Move { issue, parent }).await;
    assert_eq!(outcome.run.status, HeartbeatRunStatus::Cancelled);
    let hold_id = pause["hold"]["id"].as_str().unwrap();
    assert_eq!(
        f.post(
            &format!("/api/issues/{parent}/tree-holds/{hold_id}/release"),
            json!({})
        )
        .await
        .0,
        StatusCode::OK
    );
    let resumed = f.store.claim_next_run(f.agent).await.unwrap().unwrap();
    assert_eq!(resumed.issue_id, Some(issue));
    assert_ne!(resumed.id, outcome.run.id);
    assert!(f.store.claim_next_run(f.agent).await.unwrap().is_none());
}

#[tokio::test]
async fn deleting_the_waiver_comment_after_admission_prevents_spawn() {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    f.hold(issue, "pause", StatusCode::CREATED).await;
    let (status, comment) = f
        .post(
            &format!("/api/issues/{issue}/comments"),
            json!({"body": "Reply with the fixture detail"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{comment}");
    let comment = Uuid::parse_str(comment["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        f.post(
            &format!("/api/agents/{}/wakeup", f.agent),
            json!({"issueId": issue, "commentId": comment})
        )
        .await
        .0,
        StatusCode::ACCEPTED
    );
    let outcome = late_spawn(&f, LateSpawnChange::DeleteComment(comment)).await;
    assert_eq!(outcome.run.status, HeartbeatRunStatus::Cancelled);
}

#[tokio::test]
async fn remote_company_run_cancellation_prevents_local_spawn() {
    if serve_remote_cancel().await {
        return;
    }
    let (scratch, db, f) = remote_cancel_fixture().await;
    assert_eq!(
        f.post(&format!("/api/agents/{}/wakeup", f.agent), json!({}))
            .await
            .0,
        StatusCode::ACCEPTED
    );
    let outcome = late_spawn(&f, LateSpawnChange::CancelRun { db }).await;
    assert_eq!(outcome.run.status, HeartbeatRunStatus::Cancelled);
    f.store.pool().close().await;
    drop(scratch);
}

#[cfg(unix)]
async fn wait_for_spawn(f: &Fixture, run: Uuid) {
    tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            if f.store
                .list_run_events(run)
                .await
                .unwrap()
                .iter()
                .any(|event| event["eventType"] == "spawn")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("local spawn event");
}

#[cfg(unix)]
#[tokio::test]
async fn remote_company_run_cancellation_stops_a_running_local_process() {
    if serve_remote_cancel().await {
        return;
    }
    let (scratch, db, f) = remote_cancel_fixture().await;
    let (status, run) = f
        .post(&format!("/api/agents/{}/wakeup", f.agent), json!({}))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    let id = Uuid::parse_str(run["id"].as_str().unwrap()).unwrap();
    let mut registry = Registry::new();
    registry.register(Arc::new(
        paperclip_adapters::ProcessAdapter::new(
            json!({"command": "/bin/sh", "args": ["-c", "exec sleep 9"], "graceSec": 0.1}),
        )
        .unwrap(),
    ));
    let store = f.store.clone();
    let agent = f.agent;
    let mut runner = tokio::spawn(async move {
        heartbeat::run_once(&store, &registry, agent, None, None)
            .await
            .unwrap()
            .unwrap()
    });
    wait_for_spawn(&f, id).await;
    request_remote_cancel(
        &db,
        id,
        "remote_company_run_cancellation_stops_a_running_local_process",
    )
    .await;
    let outcome = tokio::time::timeout(TEST_TIMEOUT, &mut runner).await;
    if outcome.is_err() {
        // Let the finite fixture exit and the dispatcher settle before
        // reporting the regression.
        let _ = tokio::time::timeout(TEST_TIMEOUT, runner).await;
    }
    assert_eq!(
        outcome
            .expect("durable company cancellation did not stop the child")
            .unwrap()
            .run
            .status,
        HeartbeatRunStatus::Cancelled
    );
    f.store.pool().close().await;
    drop(scratch);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn local_pause_fences_checkout_through_group_shutdown() {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    let (status, run) = f
        .post(
            &format!("/api/agents/{}/wakeup", f.agent),
            json!({"issueId": issue}),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    let id = Uuid::parse_str(run["id"].as_str().unwrap()).unwrap();
    let mut registry = Registry::new();
    // The pipe stays open after the leader exits on TERM. Only the
    // owned process group's KILL (or the finite fixture lifetime) ends it.
    registry.register(Arc::new(
        paperclip_adapters::ProcessAdapter::new(json!({
            "command": "/bin/sh",
            "args": ["-c", r#"trap 'sleep 0.4; exit 0' TERM
            /bin/sh -c 'trap "" TERM; printf "descendant-ready %s\n" "$$"; printf "%1024s" ""; exec sleep 9' &
            wait"#],
            "graceSec": 0.6
        }))
        .unwrap(),
    ));
    let store = f.store.clone();
    let agent = f.agent;
    let mut runner = tokio::spawn(async move {
        heartbeat::run_once(&store, &registry, agent, None, None)
            .await
            .unwrap()
            .unwrap()
    });
    let descendant_pid = tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            let events = f.store.list_run_events(id).await.unwrap();
            if let Some(pid) = events
                .iter()
                .filter_map(|event| event["message"].as_str())
                .find_map(|message| {
                    message
                        .trim()
                        .strip_prefix("descendant-ready ")?
                        .parse::<u32>()
                        .ok()
                })
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("descendant started");
    let hold = f.hold(issue, "pause", StatusCode::CREATED).await;
    let hold_id = hold["hold"]["id"].as_str().unwrap();
    assert_eq!(
        f.post(
            &format!("/api/issues/{issue}/tree-holds/{hold_id}/release"),
            json!({})
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        f.store.get_issue(issue).await.unwrap().checkout_run_id,
        Some(id)
    );
    assert!(f.store.claim_next_run(f.agent).await.unwrap().is_none());
    let outcome = tokio::time::timeout(TEST_TIMEOUT, &mut runner).await;
    if outcome.is_err() {
        let _ = tokio::time::timeout(TEST_TIMEOUT, runner).await;
    }
    assert_eq!(
        outcome
            .expect("dispatcher did not finish bounded group shutdown")
            .unwrap()
            .run
            .status,
        HeartbeatRunStatus::Cancelled
    );
    let resumed = f.store.claim_next_run(f.agent).await.unwrap().unwrap();
    assert_eq!(resumed.issue_id, Some(issue));
    assert_ne!(resumed.id, id);
    assert!(
        !running_fixture_pid(descendant_pid),
        "replacement claimed while the fixture descendant could still run"
    );
}

// A natural exit still releases checkout when the command left a helper.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_finished_run_releases_checkout_while_a_background_process_survives() {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    let (status, run) = f
        .post(
            &format!("/api/agents/{}/wakeup", f.agent),
            json!({"issueId": issue}),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    let id = Uuid::parse_str(run["id"].as_str().unwrap()).unwrap();
    let mut registry = Registry::new();
    registry.register(Arc::new(
        paperclip_adapters::ProcessAdapter::new(json!({
            "command": "/bin/sh",
            "args": ["-c", r#"sleep 8 >/dev/null 2>&1 </dev/null &
            printf "background %s\n" "$!""#],
        }))
        .unwrap(),
    ));
    let outcome = tokio::time::timeout(
        TEST_TIMEOUT,
        heartbeat::run_once(&f.store, &registry, f.agent, None, None),
    )
    .await
    .expect("finished run settles without waiting for the background process")
    .unwrap()
    .unwrap();
    assert_eq!(outcome.run.status, HeartbeatRunStatus::Succeeded);
    let background: u32 = f
        .store
        .list_run_events(id)
        .await
        .unwrap()
        .iter()
        .filter_map(|event| event["message"].as_str())
        .find_map(|message| message.trim().strip_prefix("background ")?.parse().ok())
        .expect("background process id");
    assert!(
        std::path::Path::new(&format!("/proc/{background}")).exists(),
        "the background process must still be alive for this check to mean anything"
    );
    let settled = f.store.get_issue(issue).await.unwrap();
    assert_eq!(settled.checkout_run_id, None);
    assert_eq!(settled.execution_run_id, None);
}

struct RemoteCancelDb(std::path::PathBuf);

impl Drop for RemoteCancelDb {
    fn drop(&mut self) {
        for name in [
            "fixture.db",
            "fixture.db-shm",
            "fixture.db-wal",
            "fake-claude",
            "pid",
            "pids",
            "node_modules/.bin/gemini",
        ] {
            let _ = std::fs::remove_file(self.0.join(name));
        }
        let _ = std::fs::remove_dir(self.0.join("node_modules/.bin"));
        let _ = std::fs::remove_dir(self.0.join("node_modules"));
        let _ = std::fs::remove_dir(&self.0);
    }
}

async fn remote_cancel_fixture() -> (RemoteCancelDb, String, Fixture) {
    let scratch =
        RemoteCancelDb(std::env::temp_dir().join(format!("phase44-cancel-{}", Uuid::new_v4())));
    std::fs::create_dir(&scratch.0).unwrap();
    let db = format!(
        "sqlite://{}?mode=rwc",
        scratch.0.join("fixture.db").display()
    );
    let f = Fixture::from_store(Store::connect(&db).await.unwrap(), false).await;
    (scratch, db, f)
}

#[tokio::test]
async fn sqlite_writer_contention_creates_issue_document() {
    let (_scratch, db, f) = remote_cancel_fixture().await;
    let issue = f.issue(None, IssueStatus::Todo, false).await;
    let writer = Store::connect(&db).await.unwrap();
    let lock = writer.pool().begin_with("BEGIN IMMEDIATE").await.unwrap();
    let path = format!("/api/issues/{issue}/documents/plan");
    use tracing::instrument::WithSubscriber;

    let subscriber = tracing_subscriber::fmt().with_test_writer().finish();
    let mut put = std::pin::pin!(
        f.send(
            "PUT",
            &path,
            None,
            Some(json!({"format": "markdown", "body": "A plan"})),
        )
        .with_subscriber(subscriber)
    );
    let early_response = tokio::time::timeout(Duration::from_millis(400), &mut put).await;
    lock.commit().await.unwrap();
    if let Ok((status, body)) = early_response {
        panic!("document write completed while SQLite was locked: {status} {body}");
    }
    let (status, body) = put.await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["body"], "A plan");
}

async fn request_remote_cancel(db: &str, run: Uuid, test: &str) {
    let output = tokio::time::timeout(
        TEST_TIMEOUT,
        tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env("PAPERCLIP_PHASE44_CANCEL_DB", db)
            .env("PAPERCLIP_PHASE44_CANCEL_RUN", run.to_string())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("remote cancel server timed out")
    .unwrap();
    assert!(
        output.status.success(),
        "remote cancel server failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn serve_remote_cancel() -> bool {
    let Ok(db) = std::env::var("PAPERCLIP_PHASE44_CANCEL_DB") else {
        return false;
    };
    let run = std::env::var("PAPERCLIP_PHASE44_CANCEL_RUN").unwrap();
    let store = Store::connect(&db).await.unwrap();
    let request = Request::builder()
        .method("POST")
        .uri(format!("/api/heartbeat-runs/{run}/cancel"))
        .header("host", "localhost")
        .body(Body::empty())
        .unwrap();
    let mut request = request;
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 0))));
    let response = app(AppState::new(store.clone(), fixture_config(false)))
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["status"], "cancelled");
    store.pool().close().await;
    true
}

#[cfg(unix)]
#[tokio::test]
async fn process_adapter_aborts_and_joins_a_reader_past_its_drain_deadline() {
    let adapter = paperclip_adapters::ProcessAdapter::new(
        json!({"command": "/bin/sh", "args": ["-c", "printf fixture"]}),
    )
    .unwrap();
    let ctx = ExecCtx::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        json!({}),
        Default::default(),
    );
    // The spawn event fills the channel. Keep it full until execute returns
    // to force the output reader past its drain deadline.
    let (events, mut observed) = mpsc::channel(1);
    let execution = tokio::time::timeout(TEST_TIMEOUT, adapter.execute(&ctx, events))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(execution.exit_code, Some(0));
    assert!(matches!(
        observed.recv().await,
        Some(AdapterEvent::Spawn { .. })
    ));
    assert!(
        observed.recv().await.is_none(),
        "pipe reader outlived adapter shutdown"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn prepared_reply_still_runs_if_the_pause_clears_before_spawn() {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    sqlx::query("UPDATE issues SET description = 'ordinary task body' WHERE id = ?")
        .bind(issue.to_string())
        .execute(f.store.pool())
        .await
        .unwrap();
    let pause = f.hold(issue, "pause", StatusCode::CREATED).await;
    let hold = pause["hold"]["id"].as_str().unwrap().parse().unwrap();
    let (status, comment) = f
        .post(
            &format!("/api/issues/{issue}/comments"),
            json!({"body": "Reply with the fixture detail"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        f.post(
            &format!("/api/agents/{}/wakeup", f.agent),
            json!({"issueId": issue, "commentId": comment["id"]})
        )
        .await
        .0,
        StatusCode::ACCEPTED
    );
    let result = late_spawn(&f, LateSpawnChange::Release { issue, hold }).await;
    assert_eq!(result.run.status, HeartbeatRunStatus::Succeeded);
    let events = f.store.list_run_events(result.run.id).await.unwrap();
    let output = events
        .iter()
        .filter_map(|event| event["message"].as_str())
        .collect::<String>();
    assert!(
        output.contains("Verified human comment:\nReply with the fixture detail"),
        "{output}"
    );
    assert!(!output.contains("ordinary task body"));
    assert_eq!(output.matches("phase44-reply-invoked").count(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn vendor_terminal_result_and_cost_survive_open_stdout() {
    use std::os::unix::fs::PermissionsExt;
    let temp = RemoteCancelDb(std::env::temp_dir().join(format!("phase44-cli-{}", Uuid::new_v4())));
    std::fs::create_dir(&temp.0).unwrap();
    let program = temp.0.join("fake-claude");
    std::fs::write(&program, r#"#!/bin/sh
sleep 8 &
printf '%s\n' '{"type":"result","is_error":true,"api_error_status":401,"result":"Unauthorized","session_id":"fixture","total_cost_usd":0.25,"usage":{"input_tokens":3,"output_tokens":2}}'
"#).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let f = Fixture::new(false).await;
    sqlx::query("UPDATE agents SET adapter_type = 'claude_local', adapter_config = ? WHERE id = ?")
        .bind(json!({"command": program}).to_string())
        .bind(f.agent.to_string())
        .execute(f.store.pool())
        .await
        .unwrap();
    heartbeat::wake(
        &f.store,
        f.company,
        f.agent,
        None,
        "assignment",
        &json!({}),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let result = tokio::time::timeout(
        TEST_TIMEOUT,
        heartbeat::run_once(&f.store, &Registry::new(), f.agent, None, None),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert_eq!(
        result.run.status,
        HeartbeatRunStatus::Failed,
        "{:?}",
        result.run.error
    );
    assert!(
        result
            .run
            .error
            .as_deref()
            .unwrap()
            .contains("Unauthorized")
    );
    let cost: (i64, i64, String) = sqlx::query_as(
        "SELECT amount_sub_cents, input_tokens, billing_type FROM cost_events \
         WHERE heartbeat_run_id = ?",
    )
    .bind(result.run.id.to_string())
    .fetch_one(f.store.pool())
    .await
    .unwrap();
    // There is no key, so that a plan pays for it.
    assert_eq!(cost, (0, 3, "subscription_included".to_owned()));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn successful_gemini_probe_with_helper_allows_acp_launch() {
    use std::os::unix::fs::PermissionsExt;
    let temp =
        RemoteCancelDb(std::env::temp_dir().join(format!("phase44-gemini-{}", Uuid::new_v4())));
    std::fs::create_dir(&temp.0).unwrap();
    let bin = temp.0.join("node_modules/.bin");
    std::fs::create_dir_all(&bin).unwrap();
    let program = bin.join("gemini");
    std::fs::write(&program, r#"#!/usr/bin/env python3
import json, subprocess, sys
if sys.argv[1:] == ["--version"]:
    subprocess.Popen(["/bin/sleep", "8"], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    print("0.33.0")
    sys.exit(0)
for line in sys.stdin:
    msg = json.loads(line)
    method = msg["method"]
    if method == "initialize":
        data = {"protocolVersion": 1, "agentCapabilities": {}}
    elif method == "session/new":
        data = {"sessionId": "fixture"}
    elif method == "session/prompt":
        data = {"stopReason": "end_turn"}
    else:
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": data}), flush=True)
"#).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let f = Fixture::new(false).await;
    sqlx::query("UPDATE agents SET adapter_type = 'gemini_local', adapter_config = ? WHERE id = ?")
        .bind(json!({"engine": "acp", "cwd": temp.0}).to_string())
        .bind(f.agent.to_string())
        .execute(f.store.pool())
        .await
        .unwrap();
    heartbeat::wake(
        &f.store,
        f.company,
        f.agent,
        None,
        "assignment",
        &json!({}),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let result = tokio::time::timeout(
        TEST_TIMEOUT,
        heartbeat::run_once(&f.store, &Registry::new(), f.agent, None, None),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert_eq!(
        result.run.status,
        HeartbeatRunStatus::Succeeded,
        "{:?}",
        result.run.error
    );
    assert!(
        f.store
            .list_run_events(result.run.id)
            .await
            .unwrap()
            .iter()
            .any(|event| event["eventType"] == "spawn")
    );
}

#[cfg(target_os = "linux")]
fn running_fixture_pid(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            stat.rsplit_once(')')
                .map(|(_, fields)| fields.trim_start().starts_with(['Z', 'X']))
        })
        == Some(false)
}

#[cfg(target_os = "linux")]
struct FixtureLaunch(Mutex<Option<paperclip_adapters::LocalChildSpawn>>);

#[cfg(target_os = "linux")]
#[async_trait::async_trait]
impl Adapter for FixtureLaunch {
    fn type_id(&self) -> &str {
        "process"
    }
    async fn probe(&self, _: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        panic!("unexpected probe")
    }
    async fn execute(
        &self,
        ctx: &ExecCtx,
        events: mpsc::Sender<AdapterEvent>,
    ) -> Result<ExecResult, AdapterError> {
        let spawn = self.0.lock().unwrap().take().unwrap();
        let child = ctx.local_spawn_guard.as_ref().unwrap().spawn(spawn).await?;
        let pid = child.id().unwrap();
        // As what reads the output of a child does.
        tokio::spawn(async move {
            while running_fixture_pid(pid) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            drop(events);
        });
        panic!("fixture panic after recorded launch")
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn failed_launch_record_stops_the_spawned_descendant() {
    verify_descendant_stopped_after_launch_failure(false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn adapter_panic_stops_the_recorded_group_before_unlocking_the_issue() {
    verify_descendant_stopped_after_launch_failure(true).await;
}

#[cfg(target_os = "linux")]
async fn verify_descendant_stopped_after_launch_failure(panic_after_record: bool) {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    let temp =
        RemoteCancelDb(std::env::temp_dir().join(format!("phase44-launch-{}", Uuid::new_v4())));
    std::fs::create_dir(&temp.0).unwrap();
    let marker = temp.0.join("pid");
    let mut registry = Registry::new();
    let child_marker = marker.clone();
    registry.register(Arc::new(FixtureLaunch(Mutex::new(Some(Box::new(
        move || {
            let mut cmd = tokio::process::Command::new("/bin/sh");
            cmd.args(["-c", "sleep 8 & echo \"$!\" > \"$1\"; wait", "fixture"])
                .arg(&child_marker)
                .kill_on_drop(true);
            let child = paperclip_adapters::LocalChild::spawn(cmd).unwrap();
            let deadline = std::time::Instant::now() + TEST_TIMEOUT;
            while std::fs::read_to_string(&child_marker).map_or(true, |text| text.trim().is_empty())
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "descendant never started"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(child)
        },
    ))))));
    if !panic_after_record {
        sqlx::query("CREATE TRIGGER phase44_fail_group BEFORE UPDATE OF tree_executor_group ON heartbeat_runs
            WHEN NEW.tree_executor_group > 1 BEGIN SELECT RAISE(ABORT, 'failed fixture launch record'); END")
            .execute(f.store.pool()).await.unwrap();
    }
    let queued = heartbeat::wake(
        &f.store,
        f.company,
        f.agent,
        Some(issue),
        "assignment",
        &json!({}),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let result = tokio::time::timeout(
        TEST_TIMEOUT,
        heartbeat::run_once(&f.store, &registry, f.agent, None, None),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    let pid = std::fs::read_to_string(marker)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(result.run.status, HeartbeatRunStatus::Failed);
    if panic_after_record {
        assert_eq!(
            result.run.error.as_deref(),
            Some("adapter panicked: fixture panic after recorded launch")
        );
    }
    // It was killed; the system may take a moment to clear it away. Left
    // alone it would live for 8 seconds.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while running_fixture_pid(pid) {
        assert!(
            std::time::Instant::now() < deadline,
            "descendant {pid} survived execution failure after launch"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!f.store.get_issue(issue).await.unwrap().is_locked());
    assert_eq!(
        f.store.get_run(queued.id).await.unwrap().status,
        HeartbeatRunStatus::Failed
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn cancel_after_leader_exit_releases_checkout_without_killing_background_work() {
    let f = Fixture::new(false).await;
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    let queued = heartbeat::wake(
        &f.store,
        f.company,
        f.agent,
        Some(issue),
        "assignment",
        &json!({}),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let temp = RemoteCancelDb(
        std::env::temp_dir().join(format!("phase44-late-cancel-{}", Uuid::new_v4())),
    );
    std::fs::create_dir(&temp.0).unwrap();
    let marker = temp.0.join("pids");
    let mut registry = Registry::new();
    registry.register(Arc::new(
        paperclip_adapters::ProcessAdapter::new(json!({
            "command": "/bin/sh",
            "args": ["-c", "sleep 8 & echo \"$$ $!\" > \"$1\"", "fixture", marker]
        }))
        .unwrap(),
    ));
    let store = f.store.clone();
    let agent = f.agent;
    let execution = tokio::spawn(async move {
        heartbeat::run_once(&store, &registry, agent, None, None)
            .await
            .unwrap()
            .unwrap()
    });
    let background = tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&marker)
                && let [leader, background] = text.split_whitespace().collect::<Vec<_>>().as_slice()
                && !std::path::Path::new(&format!("/proc/{leader}")).exists()
            {
                break background.parse::<u32>().unwrap();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    f.store.cancel_run(queued.id).await.unwrap();
    let (status, replacement) = f
        .post(
            &format!("/api/agents/{}/wakeup", f.agent),
            json!({"issueId": issue}),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replacement}");
    assert!(f.store.claim_next_run(f.agent).await.unwrap().is_none());
    assert_eq!(
        tokio::time::timeout(TEST_TIMEOUT, execution)
            .await
            .unwrap()
            .unwrap()
            .run
            .status,
        HeartbeatRunStatus::Cancelled
    );
    assert!(
        running_fixture_pid(background),
        "late cancellation killed a naturally orphaned helper"
    );
    assert!(
        !f.store.get_issue(issue).await.unwrap().is_locked(),
        "late cancellation stranded the checkout"
    );
    let claimed = f.store.claim_next_run(f.agent).await.unwrap().unwrap();
    assert_eq!(json!(claimed.id), replacement["id"]);
    assert!(f.store.claim_next_run(f.agent).await.unwrap().is_none());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_stalled_spawn_does_not_block_another_company_write() {
    let (_scratch, url, f) = remote_cancel_fixture().await;
    let other = Store::connect(&url).await.unwrap();
    let company = other
        .create_company("Independent tenant", "OTHER")
        .await
        .unwrap();
    let issue = f.issue(None, IssueStatus::Todo, true).await;
    let (ready, entered) = oneshot::channel();
    let (resume, stalled) = std::sync::mpsc::channel();
    let mut registry = Registry::new();
    registry.register(Arc::new(FixtureLaunch(Mutex::new(Some(Box::new(
        move || {
            ready.send(()).unwrap();
            stalled.recv_timeout(TEST_TIMEOUT).unwrap();
            Err(AdapterError::Spawn("fixture spawn failed".into()))
        },
    ))))));
    heartbeat::wake(
        &f.store,
        f.company,
        f.agent,
        Some(issue),
        "assignment",
        &json!({}),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let store = f.store.clone();
    let agent = f.agent;
    let run = tokio::spawn(async move {
        heartbeat::run_once(&store, &registry, agent, None, None)
            .await
            .unwrap()
            .unwrap()
    });
    tokio::time::timeout(TEST_TIMEOUT, entered)
        .await
        .unwrap()
        .unwrap();
    let written = tokio::time::timeout(
        Duration::from_secs(2),
        sqlx::query("UPDATE companies SET name = 'Committed during spawn' WHERE id = ?")
            .bind(company.id.to_string())
            .execute(other.pool()),
    )
    .await;
    if written.is_ok() {
        let pause = f.hold(issue, "pause", StatusCode::CREATED).await;
        let hold = pause["hold"]["id"].as_str().unwrap();
        assert_eq!(
            f.post(
                &format!("/api/issues/{issue}/tree-holds/{hold}/release"),
                json!({})
            )
            .await
            .0,
            StatusCode::OK
        );
        assert!(
            f.store.claim_next_run(f.agent).await.unwrap().is_none(),
            "cancelled launch must keep its checkout"
        );
    }
    resume.send(()).unwrap();
    let result = run.await.unwrap();
    assert_eq!(
        written
            .expect("the unrelated writer timed out behind spawn")
            .unwrap()
            .rows_affected(),
        1
    );
    assert_eq!(result.run.status, HeartbeatRunStatus::Cancelled);
    assert_eq!(
        f.store
            .claim_next_run(f.agent)
            .await
            .unwrap()
            .unwrap()
            .issue_id,
        Some(issue)
    );
    other.pool().close().await;
    f.store.pool().close().await;
}
