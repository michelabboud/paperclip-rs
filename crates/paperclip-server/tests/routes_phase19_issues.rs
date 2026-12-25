//! Phase 19 A2 route tests (contract 5.2 pins 2,3,5,6,7):
//! the import issues wave — `include.issues` legal in preview
//! with unconditional-create `issuePlans`, single-tx apply via
//! the store issues op (resolution, goal derivation, preserved
//! timestamps, comments, forward parent/blockedBy edges,
//! warn-and-continue skips, deferred sub-shapes loud), the
//! recurring abort, the no-op shapes, and export
//! `include.issues` staying deferred loud 422. Oneshot +
//! in-memory SQLite only; fake fixtures; no ports, no network.

use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use paperclip_domain::{AdapterType, AgentRole, AgentStatus, GoalLevel};
use paperclip_server::AppState;
use paperclip_server::config::Config;
use paperclip_server::routes_portability::routes as portability_routes;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

async fn setup() -> (Router, paperclip_db::Store) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let config = Config::from_getter(|_| None).expect("local_trusted config");
    let state = AppState::new(store.clone(), config);
    (portability_routes().with_state(state), store)
}

fn request(method: Method, uri: &str, body: Value) -> Request<Body> {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
        IpAddr::from([127, 0, 0, 1]),
        49152,
    )));
    req
}

async fn send(router: &Router, method: Method, uri: &str, body: Value) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(request(method, uri, body))
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body bytes");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn import_body(
    company_id: Uuid,
    manifest: Value,
    include: Value,
    strategy: &str,
    name_overrides: Value,
) -> Value {
    json!({
        "source": {
            "type": "inline",
            "files": { "manifest.json": manifest.to_string() }
        },
        "target": { "mode": "existing_company", "companyId": company_id.to_string() },
        "include": include,
        "collisionStrategy": strategy,
        "nameOverrides": name_overrides,
    })
}

fn preview_uri(company_id: Uuid) -> String {
    format!("/api/companies/{company_id}/imports/preview")
}

fn apply_uri(company_id: Uuid) -> String {
    format!("/api/companies/{company_id}/imports/apply")
}

fn joined(body: &Value, key: &str) -> String {
    body[key]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn boss_agent() -> Value {
    json!({
        "slug": "boss", "name": "Boss", "role": "engineer", "title": null,
        "capabilities": null, "reportsToSlug": null,
        "adapterType": "claude_local", "adapterConfig": {},
        "runtimeConfig": {}, "permissions": {}, "budgetMonthlyCents": 0
    })
}

async fn seed_existing_agent(store: &paperclip_db::Store, company_id: Uuid, name: &str) -> Uuid {
    store
        .create_agent(
            company_id,
            name,
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("agent")
        .id
}

async fn issues_of(store: &paperclip_db::Store, company_id: Uuid) -> Vec<paperclip_domain::Issue> {
    store
        .list_issues(company_id, None, None)
        .await
        .expect("issues")
}

fn issue_by_title<'a>(
    issues: &'a [paperclip_domain::Issue],
    title: &str,
) -> &'a paperclip_domain::Issue {
    issues
        .iter()
        .find(|issue| issue.title == title)
        .unwrap_or_else(|| panic!("issue {title} in {issues:?}"))
}

async fn blocks_count(
    store: &paperclip_db::Store,
    company_id: Uuid,
    blocker: Uuid,
    blocked: Uuid,
) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM issue_relations WHERE company_id = ? AND issue_id = ? \
         AND related_issue_id = ? AND type = 'blocks'",
    )
    .bind(company_id.to_string())
    .bind(blocker.to_string())
    .bind(blocked.to_string())
    .fetch_one(store.pool())
    .await
    .expect("relation count")
}

/// Preview (pin 7 case 11): exact plan shape/order, derived
/// slug, nameOverrides after the loop, recurring reason +
/// deferred error, agent_safe policy errors, title-required,
/// and the non-bool include error. Preview writes nothing.
#[tokio::test]
async fn preview_issue_plans_shape_recurring_policy_and_non_bool() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let manifest = json!({
        "agents": [],
        "projects": [],
        "issues": [
            { "slug": "plain-issue", "title": "Plain Issue" },
            { "title": "Derived One" },
            { "slug": "rec-issue", "title": "Rec Issue",
              "routine": { "triggers": [{ "kind": "schedule" }] } },
            { "slug": "hook-issue", "title": "Hook Issue",
              "routine": { "triggers": [{ "kind": "webhook" }] } },
            { "slug": "shaped-issue", "title": "Shaped Issue",
              "executionWorkspaceSettings": { "mode": "shared" } },
            { "slug": "override-issue", "title": "Override Issue",
              "assigneeAdapterOverrides": { "adapterType": "process" } },
            { "slug": "no-title-issue" },
            {}
        ]
    });
    let (status, body) = send(
        &router,
        Method::POST,
        &preview_uri(company.id),
        import_body(
            company.id,
            manifest,
            json!({ "issues": true }),
            "skip",
            json!({ "plain-issue": "Plain Renamed" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["include"]["issues"], json!(true), "{body}");
    let plans = body["plan"]["issuePlans"].as_array().expect("issuePlans");
    // The {} entry errors and plans nothing; the slug-only
    // entry plans with plannedTitle == slug (pin 1 fallback).
    assert_eq!(plans.len(), 7, "{body}");
    assert_eq!(
        plans[0],
        json!({
            "slug": "plain-issue",
            "action": "create",
            "plannedTitle": "Plain Renamed",
            "reason": Value::Null,
        }),
        "{plans:?}"
    );
    assert_eq!(
        plans[1],
        json!({
            "slug": "derived-one",
            "action": "create",
            "plannedTitle": "Derived One",
            "reason": Value::Null,
        }),
        "{plans:?}"
    );
    assert_eq!(plans[2]["slug"], json!("rec-issue"));
    assert_eq!(
        plans[2]["reason"],
        json!("Recurring task will be imported as a routine.")
    );
    assert_eq!(plans[3]["slug"], json!("hook-issue"));
    assert_eq!(
        plans[3]["reason"],
        json!("Recurring task will be imported as a routine.")
    );
    assert_eq!(plans[6]["slug"], json!("no-title-issue"));
    assert_eq!(plans[6]["plannedTitle"], json!("no-title-issue"));
    let errors = joined(&body, "errors");
    assert_eq!(
        errors.matches("Issue title is required").count(),
        1,
        "{errors}"
    );
    assert!(
        errors.contains(
            "Issue \"rec-issue\" routine import is deferred in the bounded portability slice"
        ),
        "{errors}"
    );
    assert!(
        errors.contains(
            "Issue \"hook-issue\" routine import is deferred in the bounded portability slice"
        ),
        "{errors}"
    );
    assert!(
        errors.contains("Safe import does not allow task shaped-issue executionWorkspaceSettings."),
        "{errors}"
    );
    assert!(
        errors.contains("Safe import does not allow task override-issue assigneeAdapterOverrides."),
        "{errors}"
    );
    assert!(
        errors.contains("Safe import does not allow routine task hook-issue webhook triggers."),
        "{errors}"
    );
    assert!(
        !errors.contains("routine task rec-issue"),
        "schedule trigger passes: {errors}"
    );
    assert_eq!(issues_of(&store, company.id).await.len(), 0);

    // Non-bool include.issues: pinned boolean error, no plans.
    let (status, body) = send(
        &router,
        Method::POST,
        &preview_uri(company.id),
        import_body(
            company.id,
            json!({ "agents": [], "projects": [], "issues": [] }),
            json!({ "issues": "yes" }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        joined(&body, "errors").contains("include.issues must be a boolean"),
        "{body}"
    );
    assert_eq!(body["plan"]["issuePlans"], json!([]), "{body}");
}

/// Apply create (pin 7 case 1): defaults backlog/medium,
/// contiguous identifiers ignoring any manifest identifier,
/// `{slug,id,title,action,reason}` response rows, activity
/// `issueCount` pin.
#[tokio::test]
async fn apply_issues_create_defaults_identifiers_response_and_activity() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let manifest = json!({
        "agents": [],
        "projects": [],
        "issues": [
            { "slug": "first", "title": "First", "identifier": "ACM-99" },
            { "slug": "second", "title": "Second", "description": "body text" }
        ]
    });
    let (status, body) = send(
        &router,
        Method::POST,
        &apply_uri(company.id),
        import_body(
            company.id,
            manifest,
            json!({ "issues": true }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let issues_out = body["issues"].as_array().expect("issues out");
    assert_eq!(issues_out.len(), 2, "{body}");
    for row in issues_out {
        let keys: Vec<&str> = row
            .as_object()
            .expect("row object")
            .keys()
            .map(String::as_str)
            .collect();
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        assert_eq!(
            sorted,
            vec!["action", "id", "reason", "slug", "title"],
            "{row}"
        );
        assert_eq!(row["action"], json!("created"), "{row}");
    }
    assert_eq!(issues_out[0]["title"], json!("First"));
    assert_eq!(issues_out[1]["title"], json!("Second"));

    let issues = issues_of(&store, company.id).await;
    assert_eq!(issues.len(), 2);
    let first = issue_by_title(&issues, "First");
    let second = issue_by_title(&issues, "Second");
    assert_eq!(first.status.as_str(), "backlog");
    assert_eq!(first.priority.as_str(), "medium");
    assert_eq!(second.description.as_deref(), Some("body text"));
    let mut numbers: Vec<i64> = issues
        .iter()
        .filter_map(|issue| issue.issue_number)
        .collect();
    numbers.sort_unstable();
    assert_eq!(numbers, vec![1, 2]);
    let mut identifiers: Vec<&str> = issues
        .iter()
        .filter_map(|issue| issue.identifier.as_deref())
        .collect();
    identifiers.sort_unstable();
    assert_eq!(identifiers, vec!["ACM-1", "ACM-2"]);
    assert_eq!(first.identifier.as_deref(), Some("ACM-1"));

    let details_text: String = sqlx::query_scalar(
        "SELECT details FROM activity_log WHERE company_id = ? AND action = 'company.imported'",
    )
    .bind(company.id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("activity row");
    let details: Value = serde_json::from_str(&details_text).expect("details json");
    assert_eq!(details["issueCount"], json!(2), "{details}");
}

/// Skip-link (pin 7 case 2): with skip collisions the issue
/// resolves the EXISTING project and agent ids.
#[tokio::test]
async fn apply_issues_skip_links_existing_project_and_agent() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let project = store
        .create_project(company.id, None, "Alpha", None)
        .await
        .expect("project");
    let boss = seed_existing_agent(&store, company.id, "Boss").await;
    let manifest = json!({
        "agents": [boss_agent()],
        "projects": [
            { "slug": "alpha", "name": "Alpha", "status": "planned", "workspaces": [] }
        ],
        "issues": [
            { "slug": "linked", "title": "Linked",
              "projectSlug": "alpha", "assigneeAgentSlug": "boss" }
        ]
    });
    let (status, body) = send(
        &router,
        Method::POST,
        &apply_uri(company.id),
        import_body(
            company.id,
            manifest,
            json!({ "projects": true, "issues": true }),
            "skip",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["issues"][0]["action"], json!("created"), "{body}");
    let issues = issues_of(&store, company.id).await;
    let linked = issue_by_title(&issues, "Linked");
    assert_eq!(linked.project_id, Some(project.id));
    assert_eq!(linked.assignee_agent_id, Some(boss));
    assert_eq!(
        store
            .list_projects(company.id)
            .await
            .expect("projects")
            .len(),
        1
    );
}

/// Rename trap + workspace (pin 7 cases 3/8): a renamed
/// project's manifest slug resolves the NEW project id; an
/// imported workspace key resolves silently while an unknown
/// key warns with the exact pin-5 string.
#[tokio::test]
async fn apply_issues_rename_trap_and_workspace_resolution() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let existing = store
        .create_project(company.id, None, "Alpha", None)
        .await
        .expect("existing project");
    let manifest = json!({
        "agents": [],
        "projects": [
            { "slug": "alpha", "name": "Alpha", "status": "planned",
              "workspaces": [{ "key": "main", "name": "Main" }] }
        ],
        "issues": [
            { "slug": "trapped", "title": "Trapped",
              "projectSlug": "alpha", "projectWorkspaceKey": "main" },
            { "slug": "lost-ws", "title": "Lost WS",
              "projectSlug": "alpha", "projectWorkspaceKey": "nope" }
        ]
    });
    let (status, body) = send(
        &router,
        Method::POST,
        &apply_uri(company.id),
        import_body(
            company.id,
            manifest,
            json!({ "projects": true, "issues": true }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let projects = store.list_projects(company.id).await.expect("projects");
    assert_eq!(projects.len(), 2, "{projects:?}");
    let renamed = projects
        .iter()
        .find(|p| p.name == "Alpha 2")
        .expect("renamed project");
    let issues = issues_of(&store, company.id).await;
    assert_eq!(
        issue_by_title(&issues, "Trapped").project_id,
        Some(renamed.id)
    );
    assert_eq!(
        issue_by_title(&issues, "Lost WS").project_id,
        Some(renamed.id)
    );
    let warnings = joined(&body, "warnings");
    assert!(
        !warnings.contains("references workspace key main"),
        "{warnings}"
    );
    assert!(
        warnings.contains(
            "Task lost-ws references workspace key nope, but that workspace was not imported."
        ),
        "{warnings}"
    );
    let _ = existing;
}

/// Forward edges (pin 7 case 3): manifest order
/// child-before-parent + forward blockedBy resolve in the
/// batch second passes.
#[tokio::test]
async fn apply_issues_forward_parent_and_blocker_edges() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let manifest = json!({
        "agents": [],
        "projects": [],
        "issues": [
            { "slug": "child", "title": "Child",
              "parentSlug": "parent-task", "blockedBy": ["blocker-task"] },
            { "slug": "blocker-task", "title": "Blocker Task" },
            { "slug": "parent-task", "title": "Parent Task" }
        ]
    });
    let (status, body) = send(
        &router,
        Method::POST,
        &apply_uri(company.id),
        import_body(
            company.id,
            manifest,
            json!({ "issues": true }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let issues = issues_of(&store, company.id).await;
    let child = issue_by_title(&issues, "Child");
    let parent = issue_by_title(&issues, "Parent Task");
    let blocker = issue_by_title(&issues, "Blocker Task");
    assert_eq!(child.parent_id, Some(parent.id));
    assert_eq!(
        blocks_count(&store, company.id, blocker.id, child.id).await,
        1
    );
    assert!(!joined(&body, "warnings").contains("was skipped"), "{body}");
}

/// Warn-and-skip edges (pin 7 case 4): self/missing/cycle
/// parents and blockers produce the exact pin-5 strings,
/// blocker-self stays silent, and every issue still creates
/// with the bad edges absent.
#[tokio::test]
async fn apply_issues_edge_skips_warn_exact_strings() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let manifest = json!({
        "agents": [],
        "projects": [],
        "issues": [
            { "slug": "self-parent", "title": "Self Parent", "parentSlug": "self-parent" },
            { "slug": "orphan", "title": "Orphan", "parentSlug": "ghost" },
            { "slug": "cycle-a", "title": "Cycle A", "parentSlug": "cycle-b" },
            { "slug": "cycle-b", "title": "Cycle B", "parentSlug": "cycle-a" },
            { "slug": "self-blocked", "title": "Self Blocked", "blockedBy": ["self-blocked"] },
            { "slug": "blocked-ghost", "title": "Blocked Ghost", "blockedBy": ["ghost-b"] },
            { "slug": "lock-a", "title": "Lock A", "blockedBy": ["lock-b"] },
            { "slug": "lock-b", "title": "Lock B", "blockedBy": ["lock-a"] }
        ]
    });
    let (status, body) = send(
        &router,
        Method::POST,
        &apply_uri(company.id),
        import_body(
            company.id,
            manifest,
            json!({ "issues": true }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let issues = issues_of(&store, company.id).await;
    assert_eq!(issues.len(), 8, "{issues:?}");
    for title in ["Self Parent", "Orphan", "Cycle B"] {
        assert_eq!(issue_by_title(&issues, title).parent_id, None, "{title}");
    }
    // cycle-a -> cycle-b was accepted (listed first).
    assert_eq!(
        issue_by_title(&issues, "Cycle A").parent_id,
        Some(issue_by_title(&issues, "Cycle B").id)
    );
    let lock_a = issue_by_title(&issues, "Lock A");
    let lock_b = issue_by_title(&issues, "Lock B");
    assert_eq!(
        blocks_count(&store, company.id, lock_b.id, lock_a.id).await,
        1
    );
    assert_eq!(
        blocks_count(&store, company.id, lock_a.id, lock_b.id).await,
        0
    );
    let self_blocked = issue_by_title(&issues, "Self Blocked");
    assert_eq!(
        blocks_count(&store, company.id, self_blocked.id, self_blocked.id).await,
        0
    );

    let warnings = joined(&body, "warnings");
    for expected in [
        "Task self-parent parent self-parent was skipped because it would create a parent cycle.",
        "Task orphan parent ghost was skipped because that task was not imported.",
        "Task cycle-b parent cycle-a was skipped because it would create a parent cycle.",
        "Task blocked-ghost blocker ghost-b was skipped because that task was not imported.",
        "Task lock-b blocker lock-a was skipped because it would create a blocking cycle.",
    ] {
        assert!(warnings.contains(expected), "{expected} in:\n{warnings}");
    }
    assert!(
        !warnings.contains("Task self-blocked blocker self-blocked"),
        "blocker self is a SILENT skip:\n{warnings}"
    );
}

/// Bad enums + assignee gates (pin 7 case 7): bogus
/// status/priority fall back silently, done stamps
/// completed_at, unassigned in_progress downgrades to todo
/// with the exact warning, and a pending_approval assignee
/// warns with its status and stays unassigned.
#[tokio::test]
async fn apply_issues_bad_enums_done_downgrade_and_pending_assignee() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let boss = seed_existing_agent(&store, company.id, "Boss").await;
    let pending = seed_existing_agent(&store, company.id, "Pending Pete").await;
    store
        .set_agent_status(pending, AgentStatus::PendingApproval)
        .await
        .expect("pending status");
    let manifest = json!({
        "agents": [],
        "projects": [],
        "issues": [
            { "slug": "bogus", "title": "Bogus", "status": "bogus", "priority": "bogus" },
            { "slug": "finished", "title": "Finished", "status": "done" },
            { "slug": "downgraded", "title": "Downgraded", "status": "in_progress" },
            { "slug": "running", "title": "Running", "status": "in_progress",
              "assigneeAgentSlug": "boss" },
            { "slug": "pending-held", "title": "Pending Held",
              "assigneeAgentSlug": "pending-pete" }
        ]
    });
    let (status, body) = send(
        &router,
        Method::POST,
        &apply_uri(company.id),
        import_body(
            company.id,
            manifest,
            json!({ "issues": true }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let issues = issues_of(&store, company.id).await;
    let bogus = issue_by_title(&issues, "Bogus");
    assert_eq!(bogus.status.as_str(), "backlog");
    assert_eq!(bogus.priority.as_str(), "medium");
    let finished = issue_by_title(&issues, "Finished");
    assert_eq!(finished.status.as_str(), "done");
    assert!(finished.completed_at.is_some(), "{finished:?}");
    let downgraded = issue_by_title(&issues, "Downgraded");
    assert_eq!(downgraded.status.as_str(), "todo");
    let running = issue_by_title(&issues, "Running");
    assert_eq!(running.status.as_str(), "in_progress");
    assert_eq!(running.assignee_agent_id, Some(boss));
    let pending_held = issue_by_title(&issues, "Pending Held");
    assert_eq!(pending_held.assignee_agent_id, None);
    let warnings = joined(&body, "warnings");
    assert!(
        warnings.contains(
            "Task downgraded was downgraded to todo because its assignee could not be imported as assignable work."
        ),
        "{warnings}"
    );
    assert!(
        warnings.contains(
            "Task pending-held assignee pending-pete is pending_approval; imported work was left unassigned."
        ),
        "{warnings}"
    );
}

/// Deferred loud + comments (pin 7 case 8): labels,
/// documents, workProducts, attachments, and monitor warn
/// with the exact pin-6 strings while the issue and its
/// comments still import (resolved agent author stays agent;
/// missing author falls back to system with the warning).
#[tokio::test]
async fn apply_issues_deferred_shapes_warn_and_comments_import() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let manifest = json!({
        "agents": [boss_agent()],
        "projects": [],
        "issues": [
            { "slug": "shaped", "title": "Shaped",
              "labelNames": ["bug", "env"], "labelIds": ["l-9"],
              "documents": [{ "key": "doc-1" }],
              "workProducts": [{ "id": "wp-1" }],
              "attachments": [
                  { "originalFilename": "a.txt" },
                  { "sha256": "deadbeef" }
              ],
              "monitor": { "kind": "log" },
              "comments": [
                  { "body": "from boss", "authorAgentSlug": "boss" },
                  { "body": "from ghost", "authorAgentSlug": "ghost" }
              ] }
        ]
    });
    let (status, body) = send(
        &router,
        Method::POST,
        &apply_uri(company.id),
        import_body(
            company.id,
            manifest,
            json!({ "issues": true }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["issues"][0]["action"], json!("created"), "{body}");
    let warnings = joined(&body, "warnings");
    for expected in [
        "Task \"shaped\" labels (bug, env, l-9) were not imported because issue labels are deferred in the bounded portability slice.",
        "Task \"shaped\" documents were not imported because issue documents are deferred in the bounded portability slice.",
        "Task \"shaped\" work products were not imported because issue work products are deferred in the bounded portability slice.",
        "Task \"shaped\" attachment a.txt was skipped because attachment import is deferred in the bounded portability slice.",
        "Task \"shaped\" attachment deadbeef was skipped because attachment import is deferred in the bounded portability slice.",
        "Task \"shaped\" monitor was not imported because issue monitors are deferred in the bounded portability slice.",
        "Comment on task shaped was imported as a system comment because author agent ghost was not imported.",
    ] {
        assert!(warnings.contains(expected), "{expected} in:\n{warnings}");
    }

    let issues = issues_of(&store, company.id).await;
    let shaped = issue_by_title(&issues, "Shaped");
    let boss = store
        .list_agents(company.id)
        .await
        .expect("agents")
        .into_iter()
        .find(|agent| agent.name == "Boss")
        .expect("boss");
    let comments = store.list_comments(shaped.id).await.expect("comments");
    assert_eq!(comments.len(), 2, "{comments:?}");
    let by_body = |text: &str| {
        comments
            .iter()
            .find(|comment| comment["body"] == json!(text))
            .unwrap_or_else(|| panic!("comment {text} in {comments:?}"))
    };
    let from_boss = by_body("from boss");
    assert_eq!(from_boss["authorType"], json!("agent"));
    assert_eq!(from_boss["authorAgentId"], json!(boss.id.to_string()));
    let from_ghost = by_body("from ghost");
    assert_eq!(from_ghost["authorType"], json!("system"));
    assert_eq!(from_ghost["authorAgentId"], Value::Null);
}

/// Goal derivation (pin 7 case 9): project goal wins
/// (including its NULL), projectless takes the earliest
/// company goal.
#[tokio::test]
async fn apply_issues_goal_derivation_project_goal_and_earliest() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let goal = store
        .create_goal(company.id, "Only Goal", GoalLevel::Task, None, None)
        .await
        .expect("goal");
    store
        .create_project(company.id, Some(goal.id), "Goal Proj", None)
        .await
        .expect("goal project");
    store
        .create_project(company.id, None, "Plain Proj", None)
        .await
        .expect("plain project");
    let manifest = json!({
        "agents": [],
        "projects": [],
        "issues": [
            { "slug": "with-goal", "title": "With Goal", "projectSlug": "goal-proj" },
            { "slug": "no-project", "title": "No Project" },
            { "slug": "null-goal", "title": "Null Goal", "projectSlug": "plain-proj" }
        ]
    });
    let (status, body) = send(
        &router,
        Method::POST,
        &apply_uri(company.id),
        import_body(
            company.id,
            manifest,
            json!({ "issues": true }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let issues = issues_of(&store, company.id).await;
    assert_eq!(issue_by_title(&issues, "With Goal").goal_id, Some(goal.id));
    assert_eq!(issue_by_title(&issues, "No Project").goal_id, Some(goal.id));
    assert_eq!(issue_by_title(&issues, "Null Goal").goal_id, None);
}

/// Preserved timestamps (pin 7 case 10): valid RFC3339
/// values round-trip; an invalid value is ignored with the
/// warning and the import stamp stands.
#[tokio::test]
async fn apply_issues_preserved_timestamps_and_invalid_warning() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let manifest = json!({
        "agents": [],
        "projects": [],
        "issues": [
            { "slug": "stamped", "title": "Stamped",
              "createdAt": "2024-01-02T03:04:05Z",
              "startedAt": "2024-01-03T03:04:05Z" },
            { "slug": "bad-stamp", "title": "Bad Stamp", "createdAt": "not-a-date" }
        ]
    });
    let (status, body) = send(
        &router,
        Method::POST,
        &apply_uri(company.id),
        import_body(
            company.id,
            manifest,
            json!({ "issues": true }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let issues = issues_of(&store, company.id).await;
    let stamped = issue_by_title(&issues, "Stamped");
    let stamped_json = serde_json::to_value(stamped).expect("issue json");
    let created = stamped_json["createdAt"].as_str().expect("createdAt text");
    assert!(
        created.starts_with("2024-01-02T03:04:05"),
        "createdAt preserved: {created}"
    );
    let started = stamped_json["startedAt"].as_str().expect("startedAt text");
    assert!(
        started.starts_with("2024-01-03T03:04:05"),
        "startedAt preserved: {started}"
    );
    let bad = issue_by_title(&issues, "Bad Stamp");
    let bad_json = serde_json::to_value(bad).expect("issue json");
    let bad_created = bad_json["createdAt"].as_str().expect("createdAt text");
    assert!(
        !bad_created.starts_with("2024"),
        "invalid stamp ignored, import stamp stands: {bad_created}"
    );
    assert!(
        joined(&body, "warnings")
            .contains("Task bad-stamp createdAt was ignored because it is not a valid timestamp."),
        "{body}"
    );
}

/// Recurring + agent_safe policy aborts (pin 7 cases 6/8):
/// apply answers 422 `{error, errors}` with zero writes —
/// including zero agents from the same bundle.
#[tokio::test]
async fn apply_issues_recurring_and_policy_abort_zero_writes() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let manifest = json!({
        "agents": [boss_agent()],
        "projects": [],
        "issues": [
            { "slug": "rec-issue", "title": "Rec Issue",
              "routine": { "triggers": [{ "kind": "schedule" }] } }
        ]
    });
    let (status, body) = send(
        &router,
        Method::POST,
        &apply_uri(company.id),
        import_body(
            company.id,
            manifest,
            json!({ "issues": true }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        joined(&body, "errors").contains(
            "Issue \"rec-issue\" routine import is deferred in the bounded portability slice"
        ),
        "{body}"
    );
    assert_eq!(issues_of(&store, company.id).await.len(), 0);
    assert_eq!(
        store.list_agents(company.id).await.expect("agents").len(),
        0
    );

    let manifest = json!({
        "agents": [],
        "projects": [],
        "issues": [
            { "slug": "shaped-issue", "title": "Shaped Issue",
              "executionWorkspaceSettings": { "mode": "shared" } }
        ]
    });
    let (status, body) = send(
        &router,
        Method::POST,
        &apply_uri(company.id),
        import_body(
            company.id,
            manifest,
            json!({ "issues": true }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        joined(&body, "errors")
            .contains("Safe import does not allow task shaped-issue executionWorkspaceSettings."),
        "{body}"
    );
    assert_eq!(issues_of(&store, company.id).await.len(), 0);
}

/// Reapply (pin 7 case 5): the same bundle twice doubles
/// the count and the second batch links only within itself.
#[tokio::test]
async fn apply_issues_reapply_doubles_batch_isolated() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let manifest = json!({
        "agents": [],
        "projects": [],
        "issues": [
            { "slug": "kid", "title": "Kid", "parentSlug": "mom" },
            { "slug": "mom", "title": "Mom" }
        ]
    });
    let mut batches: Vec<(Uuid, Uuid)> = Vec::new();
    for _ in 0..2 {
        let (status, body) = send(
            &router,
            Method::POST,
            &apply_uri(company.id),
            import_body(
                company.id,
                manifest.clone(),
                json!({ "issues": true }),
                "rename",
                json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let rows = body["issues"].as_array().expect("issues");
        assert_eq!(rows.len(), 2, "{body}");
        let id_of = |title: &str| {
            rows.iter()
                .find(|row| row["title"] == json!(title))
                .map(|row| Uuid::parse_str(row["id"].as_str().expect("issue id")).expect("uuid"))
                .unwrap_or_else(|| panic!("{title} in {rows:?}"))
        };
        batches.push((id_of("Kid"), id_of("Mom")));
    }
    let issues = issues_of(&store, company.id).await;
    assert_eq!(issues.len(), 4, "{issues:?}");
    // Each batch's kid parent is ITS OWN mom, never the
    // other batch's (store batch-map-only second pass).
    for (kid_id, mom_id) in &batches {
        let kid = store.get_issue(*kid_id).await.expect("kid");
        assert_eq!(kid.parent_id, Some(*mom_id), "{kid:?}");
    }
    assert_ne!(batches[0].1, batches[1].1);
}

/// No-op shapes (pin 7 case 12): no `issues` key and
/// `include.issues=false` both plan nothing and apply as
/// the prior empty wave.
#[tokio::test]
async fn preview_and_apply_issues_noop_shapes() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let manifest = json!({
        "agents": [],
        "projects": [],
        "issues": [{ "slug": "dormant", "title": "Dormant" }]
    });
    for include in [json!({}), json!({ "issues": false })] {
        let (status, body) = send(
            &router,
            Method::POST,
            &preview_uri(company.id),
            import_body(
                company.id,
                manifest.clone(),
                include.clone(),
                "rename",
                json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["include"]["issues"], json!(false), "{body}");
        assert_eq!(body["plan"]["issuePlans"], json!([]), "{body}");

        let (status, body) = send(
            &router,
            Method::POST,
            &apply_uri(company.id),
            import_body(company.id, manifest.clone(), include, "rename", json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["issues"], json!([]), "{body}");
        assert_eq!(body["agents"], json!([]), "{body}");
        assert_eq!(body["projects"], json!([]), "{body}");
        assert_eq!(body["goals"], json!([]), "{body}");
    }
    assert_eq!(issues_of(&store, company.id).await.len(), 0);
}

/// Export stays deferred loud (pin 6): `include.issues=true`
/// answers 422 with the pinned message; explicit false is
/// accepted.
#[tokio::test]
async fn export_issues_stays_deferred_loud_422() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let uri = format!("/api/companies/{}/export", company.id);
    let (status, body) = send(
        &router,
        Method::POST,
        &uri,
        json!({ "include": { "issues": true } }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .expect("error text")
            .contains("include.issues export is deferred in the bounded portability slice"),
        "{body}"
    );
    let (status, body) = send(
        &router,
        Method::POST,
        &uri,
        json!({ "include": { "issues": false } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}
