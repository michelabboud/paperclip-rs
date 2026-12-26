//! W2-17 S2: direct task and project routes through the production
//! router. A task or project the caller may not read answers exactly as
//! a missing one, and a refused write changes nothing.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::{IssueCreator, NewIssue, Store};
use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
use paperclip_server::auth::hash_agent_key;
use paperclip_server::config::Config;
use paperclip_server::services::project_checkout::RunHost;
use paperclip_server::{AppState, app};
use serde_json::{Value, json};
use uuid::Uuid;

use tower::ServiceExt;

const OWNER: &str = "privacy-owner-key";
const STRANGER: &str = "privacy-stranger-key";
const VIEWER: &str = "privacy-viewer-key";
const PLAIN: &str = "privacy-plain-key";
const AGENT: &str = "privacy-agent-key";
const LABELLED: &str = "privacy-labelled-key";
const ADMIN: &str = "privacy-admin-key";
const STAMP: &str = "2026-01-01T00:00:00.000Z";

struct World {
    store: Store,
    router: Router,
    company: Uuid,
    owner: Uuid,
    agent: Uuid,
}

impl World {
    async fn new() -> Self {
        let store = Store::connect_memory().await.unwrap();
        let company = store.create_company("Privacy", "PRV").await.unwrap().id;
        let mut people = Vec::new();
        for (key, role) in [(OWNER, "member"), (STRANGER, "member"), (VIEWER, "viewer")] {
            let user = store
                .create_user(key, &format!("{key}@example.test"), None)
                .await
                .unwrap()
                .id;
            store
                .ensure_membership(company, "user", &user.to_string(), Some(role))
                .await
                .unwrap();
            store
                .create_board_key(
                    user,
                    Some(company),
                    key,
                    &hash_agent_key(key),
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
            people.push(user);
        }
        let admin = store
            .create_user(ADMIN, "admin@example.test", None)
            .await
            .unwrap()
            .id;
        store
            .ensure_membership(company, "user", &admin.to_string(), Some("owner"))
            .await
            .unwrap();
        sqlx::query("UPDATE \"user\" SET is_instance_admin = 1 WHERE id = ?")
            .bind(admin.to_string())
            .execute(store.pool())
            .await
            .unwrap();
        let hash = hash_agent_key(ADMIN);
        store
            .create_board_key(admin, None, ADMIN, &hash, None, None, None)
            .await
            .unwrap();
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
        for (key, label) in [
            (AGENT, people[0].to_string()),
            (LABELLED, "ops team".to_owned()),
        ] {
            store
                .insert_agent_key(agent, company, key, &hash_agent_key(key), &label)
                .await
                .unwrap();
        }
        let home = std::env::temp_dir().join(format!("task-privacy-{}", Uuid::new_v4()));
        let config = Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .unwrap();
        Self {
            router: app(AppState::new(store.clone(), config)),
            store,
            company,
            owner: people[0],
            agent,
        }
    }

    /// One that can keep secrets.
    async fn with_secrets() -> Self {
        let w = Self::new().await;
        let home = std::env::temp_dir().join(format!("task-privacy-{}", Uuid::new_v4()));
        let config = Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            "PAPERCLIP_SECRETS_MASTER_KEY" => Some("01234567890123456789012345678901".to_owned()),
            _ => None,
        })
        .unwrap();
        Self {
            router: app(AppState::new(w.store.clone(), config)),
            ..w
        }
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        key: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost")
            .header("authorization", format!("Bearer {key}"))
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4 << 20).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// Someone who may write but holds no role, so may not assign tasks.
    async fn plain_member(&self) {
        let user = self
            .store
            .create_user(PLAIN, "plain@example.test", None)
            .await
            .unwrap()
            .id;
        self.store
            .ensure_membership(self.company, "user", &user.to_string(), None)
            .await
            .unwrap();
        self.exec(
            "UPDATE company_memberships SET membership_role = NULL WHERE principal_id = ?",
            &[&user.to_string()],
        )
        .await;
        let hash = hash_agent_key(PLAIN);
        self.store
            .create_board_key(user, Some(self.company), PLAIN, &hash, None, None, None)
            .await
            .unwrap();
    }

    /// A task of the owner's.
    async fn task(&self, title: &str, project: Option<Uuid>) -> Uuid {
        let id = Uuid::now_v7();
        let new = NewIssue {
            project_id: project,
            goal_id: None,
            parent_id: None,
            title: title.to_owned(),
            description: None,
            priority: IssuePriority::Medium,
            assignee_agent_id: None,
            assignee_user_id: None,
            blocked_by_issue_ids: vec![],
        };
        let creator = IssueCreator {
            user_id: Some(self.owner.to_string()),
            ..IssueCreator::default()
        };
        self.store
            .create_issue_stamped(self.company, id, None, &new, &creator)
            .await
            .unwrap();
        id
    }

    async fn run(&self, sql: &'static str, id: Uuid) {
        sqlx::query(sql)
            .bind(id.to_string())
            .execute(self.store.pool())
            .await
            .unwrap();
    }

    async fn exec(&self, sql: &'static str, binds: &[&str]) {
        let mut query = sqlx::query(sql);
        for value in binds {
            query = query.bind((*value).to_owned());
        }
        query.execute(self.store.pool()).await.unwrap();
    }

    /// The runs before are long over, so that nobody has to wait after some
    /// that changed nothing.
    async fn lets_time_pass(&self) {
        let past = "UPDATE heartbeat_runs SET finished_at = '2026-01-01T00:00:00.000Z' \
                    WHERE finished_at IS NOT NULL";
        self.exec(past, &[]).await;
    }

    /// A finished run of the agent's on this task.
    async fn run_on(&self, issue: Uuid) -> Uuid {
        let id = Uuid::now_v7();
        self.exec(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, \
             error, created_at, updated_at) \
             VALUES (?1, ?2, ?3, 'issue', ?4, 'failed', 'Secret words', ?5, ?5)",
            &[
                &id.to_string(),
                &self.company.to_string(),
                &self.agent.to_string(),
                &issue.to_string(),
                STAMP,
            ],
        )
        .await;
        id
    }

    /// The token this run's agent calls with, and a router that takes it.
    async fn run_token(&self, run: Uuid) -> (Router, String) {
        const SECRET: &str = "0123456789abcdef0123456789abcdef";
        let home = std::env::temp_dir().join(format!("task-privacy-{}", Uuid::new_v4()));
        let config = Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            "PAPERCLIP_SIGNING_SECRET" => Some(SECRET.to_owned()),
            _ => None,
        })
        .unwrap();
        self.run(
            "UPDATE heartbeat_runs SET status = 'running' WHERE id = ?",
            run,
        )
        .await;
        let token = paperclip_server::services::run_token::mint_run_token(
            SECRET.as_bytes(),
            &config.instance_id,
            self.agent,
            self.company,
            run,
            "",
        );
        let expires = paperclip_domain::now() + time::Duration::hours(1);
        self.store
            .set_run_token(run, &paperclip_server::auth::sha256_hex(&token), expires)
            .await
            .unwrap();
        (app(AppState::new(self.store.clone(), config)), token)
    }

    async fn private_task(&self) -> Uuid {
        let id = self.task("Secret", None).await;
        self.run(
            "UPDATE issues SET visibility = 'private', privacy_root_issue_id = id WHERE id = ?",
            id,
        )
        .await;
        id
    }

    /// A document its agent wrote on this task.
    async fn document(&self, issue: Uuid) {
        let id = Uuid::now_v7().to_string();
        for (sql, binds) in [
            (
                "INSERT INTO documents (id, company_id, title, latest_body, created_by_agent_id, \
                 created_at, updated_at) VALUES (?, ?, 'Notes', 'Private words', ?, ?, ?)",
                [&id, &self.company.to_string(), &self.agent.to_string()],
            ),
            (
                "INSERT INTO issue_documents (id, company_id, issue_id, document_id, key, \
                 created_at, updated_at) VALUES (?1, ?2, ?3, ?1, 'notes', ?4, ?5)",
                [&id, &self.company.to_string(), &issue.to_string()],
            ),
        ] {
            let mut query = sqlx::query(sql);
            for value in binds.into_iter().map(String::as_str).chain([STAMP, STAMP]) {
                query = query.bind(value);
            }
            query.execute(self.store.pool()).await.unwrap();
        }
    }

    /// A vote on this task, with its export.
    async fn feedback(&self, issue: Uuid) {
        let (id, company, issue) = (
            Uuid::now_v7().to_string(),
            self.company.to_string(),
            issue.to_string(),
        );
        for sql in [
            "INSERT INTO feedback_votes (id, company_id, issue_id, target_type, target_id, \
             author_user_id, vote, created_at, updated_at) \
             VALUES (?1, ?2, ?3, 'issue_comment', ?1, 'author', 'up', ?4, ?4)",
            "INSERT INTO feedback_exports (id, company_id, feedback_vote_id, issue_id, \
             author_user_id, target_type, target_id, vote, target_summary, created_at, updated_at) \
             VALUES (?1, ?2, ?1, ?3, 'author', 'issue_comment', ?1, 'up', '{}', ?4, ?4)",
        ] {
            sqlx::query(sql)
                .bind(&id)
                .bind(&company)
                .bind(&issue)
                .bind(STAMP)
                .execute(self.store.pool())
                .await
                .unwrap();
        }
    }

    async fn private_project(&self) -> Uuid {
        let created = self.store.create_project(self.company, None, "Vault", None);
        let id = created.await.unwrap().id;
        self.run(
            "UPDATE projects SET visibility = 'private' WHERE id = ?",
            id,
        )
        .await;
        id
    }

    async fn ids(&self, path: &str, key: &str) -> Vec<String> {
        let (status, body) = self.send("GET", path, key, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let rows = body.as_array().unwrap();
        rows.iter()
            .map(|row| row["id"].as_str().unwrap().to_owned())
            .collect()
    }
}

#[tokio::test]
async fn a_hidden_task_answers_as_a_missing_one_on_every_direct_route() {
    let w = World::new().await;
    let secret = w.private_task().await;
    let row = async || -> (String, String, String) {
        sqlx::query_as("SELECT title, status, updated_at FROM issues WHERE id = ?")
            .bind(secret.to_string())
            .fetch_one(w.store.pool())
            .await
            .unwrap()
    };
    let before = row().await;
    let routes = [
        ("GET", "", None),
        ("PATCH", "", Some(json!({ "title": "Taken" }))),
        ("DELETE", "", None),
        ("PUT", "/title", Some(json!({ "title": "Taken" }))),
        ("POST", "/children", Some(json!({ "title": "Below" }))),
        ("GET", "/comments", None),
        ("POST", "/comments", Some(json!({ "body": "Hello" }))),
        ("GET", "/recent-comments", None),
        ("GET", "/activity", None),
        ("GET", "/runs", None),
        ("GET", "/diagnostics/blockers", None),
        ("GET", "/diagnostics/subtree", None),
        ("GET", "/documents", None),
        (
            "PUT",
            "/documents/plan",
            Some(json!({ "body": "Text", "format": "markdown" })),
        ),
        ("GET", "/interactions", None),
        ("GET", "/related-work", None),
        ("GET", "/heartbeat-context", None),
        ("GET", "/recovery-actions", None),
        ("POST", "/read", None),
        ("POST", "/inbox-archive", None),
        ("POST", "/admin/force-release", None),
        ("GET", "/work-products", None),
        ("GET", "/mcp-app-views", None),
        ("GET", "/tree-control/state", None),
        (
            "POST",
            "/tree-control/preview",
            Some(json!({ "mode": "pause" })),
        ),
        ("GET", "/tree-holds", None),
        ("GET", "/chat-bootstrap", None),
        ("GET", "/cost-summary", None),
    ];
    for key in [STRANGER, VIEWER, LABELLED] {
        for (method, tail, body) in &routes {
            let hidden = format!("/api/issues/{secret}{tail}");
            let missing = format!("/api/issues/{}{tail}", Uuid::now_v7());
            let hidden = w.send(method, &hidden, key, body.clone()).await;
            let missing = w.send(method, &missing, key, body.clone()).await;
            assert_eq!(hidden, missing, "{key} {method} {tail}");
            assert!(!hidden.0.is_success(), "{key} {method} {tail}");
        }
    }
    assert_eq!(row().await, before);
    for sql in [
        "SELECT COUNT(*) FROM issue_comments",
        "SELECT COUNT(*) FROM documents",
        "SELECT COUNT(*) FROM activity_log",
    ] {
        let written: i64 = sqlx::query_scalar(sql)
            .fetch_one(w.store.pool())
            .await
            .unwrap();
        assert_eq!(written, 0, "{sql}");
    }
    let below: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM issues")
        .fetch_one(w.store.pool())
        .await
        .unwrap();
    assert_eq!(below, 1);
    // By its number, too.
    let (_, seen) = w
        .send("GET", &format!("/api/issues/{secret}"), OWNER, None)
        .await;
    let number = seen["identifier"].as_str().unwrap();
    for (key, status) in [(OWNER, StatusCode::OK), (STRANGER, StatusCode::NOT_FOUND)] {
        let answer = w
            .send("GET", &format!("/api/issues/{number}"), key, None)
            .await;
        assert_eq!(answer.0, status, "{key}");
    }
    // Numbers can be guessed, so hidden and unused ones must match.
    let preview = json!({ "mode": "pause" });
    for key in [STRANGER, VIEWER] {
        for (method, tail, body) in [
            ("GET", "", None),
            ("GET", "/activity", None),
            ("POST", "/tree-control/preview", Some(preview.clone())),
        ] {
            let hidden = format!("/api/issues/{number}{tail}");
            let hidden = w.send(method, &hidden, key, body.clone()).await;
            let unused = format!("/api/issues/PRV-999{tail}");
            let unused = w.send(method, &unused, key, body).await;
            assert_eq!(hidden, unused, "{key} {method} {tail}");
        }
    }
}

#[tokio::test]
async fn a_personal_chat_is_its_persons_and_its_agents_only() {
    let w = World::new().await;
    let chat = w.private_task().await;
    sqlx::query(
        "UPDATE issues SET conversation_user_id = ?, conversation_agent_id = ?, \
         assignee_agent_id = ? WHERE id = ?",
    )
    .bind(w.owner.to_string())
    .bind(w.agent.to_string())
    .bind(w.agent.to_string())
    .bind(chat.to_string())
    .execute(w.store.pool())
    .await
    .unwrap();
    // Its person, its agent for that person, its agent for nobody.
    let path = format!("/api/issues/{chat}");
    let tasks = format!("/api/companies/{}/issues", w.company);
    for key in [OWNER, AGENT, LABELLED] {
        for tail in ["", "/comments", "/heartbeat-context"] {
            let (status, body) = w.send("GET", &format!("{path}{tail}"), key, None).await;
            assert_eq!(status, StatusCode::OK, "{key} {tail} {body}");
        }
        assert_eq!(w.ids(&tasks, key).await, [chat.to_string()], "{key}");
    }
    // What was written in the chat follows it into the company's lists.
    w.document(chat).await;
    w.feedback(chat).await;
    let artifacts = format!("/api/companies/{}/artifacts", w.company);
    let feedback = format!("/api/companies/{}/feedback-traces", w.company);
    for (key, seen) in [(OWNER, true), (ADMIN, false), (STRANGER, false)] {
        for list in [&artifacts, &feedback] {
            let (status, body) = w.send("GET", list, key, None).await;
            assert_eq!(status, StatusCode::OK, "{key} {list} {body}");
            let named = body.to_string().contains(&chat.to_string());
            assert_eq!(named, seen, "{key} {list} {body}");
        }
    }
    // Nobody else, an administrator included.
    let nowhere = format!("/api/issues/{}", Uuid::now_v7());
    for key in [ADMIN, STRANGER] {
        for (method, tail, body) in [
            ("GET", "", None),
            ("GET", "/comments", None),
            ("POST", "/comments", Some(json!({ "body": "Hello" }))),
            ("GET", "/mcp-app-views", None),
            ("GET", "/work-products", None),
            ("GET", "/tree-control/state", None),
            ("POST", "/tree-holds", Some(json!({ "mode": "pause" }))),
        ] {
            let hidden = format!("{path}{tail}");
            let hidden = w.send(method, &hidden, key, body.clone()).await;
            let missing = format!("{nowhere}{tail}");
            let missing = w.send(method, &missing, key, body).await;
            assert_eq!(hidden, missing, "{key} {method} {tail}");
            assert_eq!(hidden.0, StatusCode::NOT_FOUND, "{key} {method} {tail}");
        }
        assert!(w.ids(&tasks, key).await.is_empty(), "{key}");
    }
    // Work its person holds together with the chat: an administrator
    // sees the hold, and releases it, without hearing of the chat.
    let above = w.private_task().await;
    sqlx::query("UPDATE issues SET parent_id = ? WHERE id = ?")
        .bind(above.to_string())
        .bind(chat.to_string())
        .execute(w.store.pool())
        .await
        .unwrap();
    let holds = format!("/api/issues/{above}/tree-holds");
    let pause = Some(json!({ "mode": "pause" }));
    let (status, body) = w.send("POST", &holds, OWNER, pause).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert!(body.to_string().contains(&chat.to_string()), "{body}");
    let hold = body["hold"]["id"].as_str().unwrap();
    let hold = format!("{holds}/{hold}");
    let (status, body) = w.send("GET", &hold, ADMIN, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.to_string().contains(&chat.to_string()), "{body}");
    let release = format!("{hold}/release");
    let (status, body) = w.send("POST", &release, ADMIN, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.to_string().contains(&chat.to_string()), "{body}");
    // An administrator does read ordinary private work.
    let secret = format!("/api/issues/{}", w.private_task().await);
    let (status, _) = w.send("GET", &secret, ADMIN, None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn lists_and_counts_leave_hidden_work_out() {
    let w = World::new().await;
    let secret = w.private_task().await.to_string();
    let open = w.task("Open", None).await.to_string();
    let tasks = format!("/api/companies/{}/issues", w.company);
    assert_eq!(w.ids(&tasks, OWNER).await, [secret, open.clone()]);
    for key in [STRANGER, VIEWER, LABELLED, AGENT] {
        assert_eq!(
            w.ids(&tasks, key).await,
            std::slice::from_ref(&open),
            "{key}"
        );
    }

    let dashboard = format!("/api/companies/{}/dashboard", w.company);
    for (key, count) in [(OWNER, 2), (STRANGER, 1)] {
        let (_, body) = w.send("GET", &dashboard, key, None).await;
        let counts = body["issueCounts"].as_object().unwrap();
        let total: i64 = counts.values().filter_map(Value::as_i64).sum();
        assert_eq!(total, count, "{key} {body}");
    }
    w.run(
        "UPDATE issues SET assignee_agent_id = (SELECT id FROM agents) WHERE id <> ?",
        Uuid::nil(),
    )
    .await;
    assert_eq!(w.ids("/api/agents/me/inbox-lite", AGENT).await.len(), 2);

    let vault = w.private_project().await;
    let projects = format!("/api/companies/{}/projects", w.company);
    let vault_path = format!("/api/projects/{vault}");
    let nowhere = format!("/api/projects/{}", Uuid::now_v7());
    for key in [OWNER, STRANGER] {
        assert!(w.ids(&projects, key).await.is_empty(), "{key}");
        for (method, body) in [
            ("GET", None),
            ("PATCH", Some(json!({ "name": "Taken" }))),
            ("DELETE", None),
        ] {
            assert_eq!(
                w.send(method, &vault_path, key, body.clone()).await,
                w.send(method, &nowhere, key, body).await,
                "{key} {method}"
            );
        }
    }
    w.store
        .insert_project_access_member(w.company, vault, "user", &w.owner.to_string())
        .await
        .unwrap();
    assert_eq!(w.ids(&projects, OWNER).await, [vault.to_string()]);
    // An agent needs both itself and its person to be members.
    assert!(w.ids(&projects, AGENT).await.is_empty());
    w.store
        .insert_project_access_member(w.company, vault, "agent", &w.agent.to_string())
        .await
        .unwrap();
    assert_eq!(w.ids(&projects, AGENT).await, [vault.to_string()]);
    assert!(w.ids(&projects, STRANGER).await.is_empty());
}

#[tokio::test]
async fn work_is_not_placed_where_its_author_cannot_look() {
    let w = World::new().await;
    let secret = w.private_task().await;
    let vault = w.private_project().await;
    let tasks = format!("/api/companies/{}/issues", w.company);
    for (field, hidden) in [("parentId", secret), ("projectId", vault)] {
        let place = |id: Uuid| Some(json!({ "title": "New", field: id }));
        let refused = w.send("POST", &tasks, STRANGER, place(hidden)).await;
        let missing = w
            .send("POST", &tasks, STRANGER, place(Uuid::now_v7()))
            .await;
        assert_eq!(refused, missing, "{field}");
        assert_eq!(refused.0, StatusCode::NOT_FOUND, "{field}");
    }
    let (status, child) = w
        .send(
            "POST",
            &tasks,
            OWNER,
            Some(json!({ "title": "New", "parentId": secret })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{child}");
    // It is as private as its parent.
    let path = format!("/api/issues/{}", child["id"].as_str().unwrap());
    for (key, status) in [(OWNER, StatusCode::OK), (STRANGER, StatusCode::NOT_FOUND)] {
        assert_eq!(w.send("GET", &path, key, None).await.0, status, "{key}");
    }
}

#[tokio::test]
async fn readable_answers_do_not_name_hidden_work() {
    let w = World::new().await;
    let vault = w.private_project().await;
    let secret = w.private_task().await;
    // The owner's task under a private parent, in a private project,
    // blocked by private work; the stranger holds a grant on it alone.
    let shared = w.task("Shared", Some(vault)).await;
    w.run("UPDATE issues SET title = 'CANARY' WHERE id = ?", secret)
        .await;
    for sql in [
        "UPDATE issues SET parent_id = ? WHERE title = 'Shared'",
        "INSERT INTO issue_relations (id, company_id, issue_id, related_issue_id, type, created_at, updated_at) \
         SELECT 'edge', i.company_id, ?, i.id, 'blocks', i.created_at, i.updated_at \
         FROM issues i WHERE i.title = 'Shared'",
        "INSERT INTO issue_reference_mentions (id, company_id, source_issue_id, target_issue_id, source_kind, source_record_id, created_at) \
         SELECT 'mention', i.company_id, i.id, ?, 'title', i.id, i.created_at \
         FROM issues i WHERE i.title = 'Shared'",
    ] {
        w.run(sql, secret).await;
    }
    sqlx::query(
        "INSERT INTO issue_access_grants (id, issue_id, subject_type, subject_id, source, created_at) \
         SELECT 'grant', ?, 'user', id, 'explicit', created_at FROM \"user\" WHERE name = ?",
    )
    .bind(shared.to_string())
    .bind(STRANGER)
    .execute(w.store.pool())
    .await
    .unwrap();

    let task = format!("/api/issues/{shared}");
    let read = async |key: &'static str, tail: &str| -> Value {
        let (status, body) = w.send("GET", &format!("{task}{tail}"), key, None).await;
        assert_eq!(status, StatusCode::OK, "{key} {tail} {body}");
        body
    };
    for tail in [
        "",
        "/heartbeat-context",
        "/related-work",
        "/diagnostics/blockers",
        "/diagnostics/subtree",
        "/diagnostics/wakes",
        "/chat-bootstrap",
        "/work-products",
    ] {
        let text = read(STRANGER, tail).await.to_string();
        assert!(!text.contains("CANARY"), "{tail} {text}");
        assert!(!text.contains(&secret.to_string()), "{tail} {text}");
        assert!(!text.contains(&vault.to_string()), "{tail} {text}");
        assert!(!text.contains("Vault"), "{tail} {text}");
    }
    let tasks = format!("/api/companies/{}/issues", w.company);
    let (_, listed) = w.send("GET", &tasks, STRANGER, None).await;
    assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
    assert!(
        !listed.to_string().contains(&secret.to_string()),
        "{listed}"
    );
    // Company-wide lists show the task, but not the project it is in:
    // neither reader is a member of that.
    w.document(shared).await;
    w.feedback(shared).await;
    for sql in [
        "UPDATE feedback_exports SET project_id = ?",
        "INSERT INTO cost_events (id, company_id, agent_id, project_id, provider, model, \
         amount_sub_cents, occurred_at, created_at) \
         SELECT 'cost', a.company_id, a.id, ?, 'openai', 'm', 500, a.created_at, a.created_at \
         FROM agents a",
    ] {
        w.run(sql, vault).await;
    }
    let company = format!("/api/companies/{}", w.company);
    for key in [STRANGER, OWNER] {
        for (list, names_task) in [
            ("/artifacts", true),
            ("/feedback-traces", true),
            ("/search?q=Shared", true),
            ("/inbox/mine", key == OWNER),
            ("/costs/by-project?period=all", false),
        ] {
            let (status, body) = w.send("GET", &format!("{company}{list}"), key, None).await;
            assert_eq!(status, StatusCode::OK, "{key} {list} {body}");
            let text = body.to_string();
            if names_task {
                assert!(text.contains(&shared.to_string()), "{key} {list} {text}");
            }
            assert!(!text.contains(&vault.to_string()), "{key} {list} {text}");
            assert!(!text.contains("Vault"), "{key} {list} {text}");
        }
        // Asking for the project by ID finds what a missing one does.
        for list in ["/artifacts", "/feedback-traces", "/search"] {
            let ask = |project: Uuid| format!("{company}{list}?q=Shared&projectId={project}");
            let (status, hidden) = w.send("GET", &ask(vault), key, None).await;
            assert_eq!(status, StatusCode::OK, "{key} {list} {hidden}");
            assert!(
                !hidden.to_string().contains(&shared.to_string()),
                "{key} {list} {hidden}"
            );
        }
    }
    let (_, costs) = w
        .send(
            "GET",
            &format!("{company}/costs/by-project?period=all"),
            OWNER,
            None,
        )
        .await;
    assert_eq!(costs[0]["projectId"], Value::Null, "{costs}");
    assert_eq!(costs[0]["amountSubCents"], 500, "{costs}");
    let (_, costs) = w
        .send(
            "GET",
            &format!("{company}/costs/by-project?period=all"),
            ADMIN,
            None,
        )
        .await;
    assert_eq!(costs[0]["projectName"], "Vault", "{costs}");
    // Read before the edits: a new title drops the title's mentions.
    let related = read(OWNER, "/related-work").await;
    assert_eq!(related["outbound"][0]["issueId"], secret.to_string());
    // Writers get no more: neither the ID nor a hint that it exists.
    for edit in [
        json!({ "title": "Shared again" }),
        json!({ "executionPolicy": null }),
    ] {
        let (status, body) = w.send("PATCH", &task, STRANGER, Some(edit)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for key in ["parentId", "projectId"] {
            assert!(body.get(key).is_none(), "{key} {body}");
        }
    }
    // Something is said to be missing, so nobody trusts the rest as whole.
    let blockers = read(STRANGER, "/diagnostics/blockers").await;
    assert_eq!(blockers["omittedUnauthorizedBlockerCount"], 1);
    assert_eq!(blockers["readiness"], Value::Null);
    assert_eq!(blockers["blockers"], json!([]));

    // The owner sees the parent and blocker, but is no project member.
    let own = read(OWNER, "").await;
    assert_eq!(own["parentId"], secret.to_string());
    assert!(own["projectId"].is_null(), "{own}");
    let context = read(OWNER, "/heartbeat-context").await;
    assert_eq!(context["ancestors"][0]["title"], "CANARY");
    assert_eq!(context["issue"]["blockedBy"][0]["title"], "CANARY");
    assert_eq!(context["project"], Value::Null);
}

#[tokio::test]
async fn whoever_may_open_a_task_may_read_its_comments() {
    let w = World::new().await;
    let vault = w.private_project().await;
    // The owner made it but is not a member of its private project.
    let task = w.task("Mine", Some(vault)).await;
    let path = format!("/api/issues/{task}/comments");
    let (status, body) = w.send("GET", &path, OWNER, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = w.send("GET", &path, STRANGER, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // The project itself stays closed to them.
    let project = format!("/api/projects/{vault}");
    let (status, _) = w.send("GET", &project, OWNER, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn runs_and_activity_follow_their_task() {
    let w = World::new().await;
    let (open, secret) = (w.task("Open", None).await, w.private_task().await);
    let vault = w.private_project().await;
    let mut runs = Vec::new();
    // The company's own run, one per task, and one whose task is gone.
    for (scope, issue) in [
        ("company", None),
        ("issue", Some(open)),
        ("issue", Some(secret)),
        ("issue", None),
    ] {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, \
             error, usage_json, result_json, started_at, finished_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'failed', 'Secret words', \
             '{\"input_tokens\": 7, \"note\": \"Secret words\"}', \
             '{\"total_cost_usd\": 0.5, \"text\": \"Secret words\"}', ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(w.company.to_string())
        .bind(w.agent.to_string())
        .bind(scope)
        .bind(issue.map(|id: Uuid| id.to_string()))
        .bind(STAMP)
        .bind("2026-01-01T00:00:02.000Z")
        .bind(STAMP)
        .bind(STAMP)
        .execute(w.store.pool())
        .await
        .unwrap();
        runs.push(id);
    }
    for (kind, id) in [("issue", open), ("issue", secret), ("project", vault)] {
        w.store
            .log_activity(
                w.company,
                "user",
                "someone",
                "test.changed",
                kind,
                &id.to_string(),
                None,
                None,
                &json!({}),
            )
            .await
            .unwrap();
    }
    let list = format!("/api/companies/{}/heartbeat-runs", w.company);
    let nowhere = format!("/api/heartbeat-runs/{}", Uuid::now_v7());
    // Nobody reads a run whose task is gone: whose it was is unknown.
    for (key, readable) in [
        (OWNER, [true, true, true, false]),
        (ADMIN, [true, true, true, false]),
        (STRANGER, [true, true, false, false]),
    ] {
        let (status, rows) = w.send("GET", &list, key, None).await;
        assert_eq!(status, StatusCode::OK, "{key} {rows}");
        let rows = rows.as_array().unwrap();
        assert_eq!(rows.len(), runs.len(), "{key}");
        for (id, readable) in runs.iter().zip(readable) {
            let row = rows.iter().find(|row| row["id"] == json!(id)).unwrap();
            if readable {
                assert_eq!(row["error"], "Secret words", "{key} {row}");
                assert_eq!(row["redacted"], Value::Null, "{key} {row}");
            } else {
                assert_eq!(row["redacted"], true, "{key} {row}");
                assert_eq!(row["status"], "failed", "{key} {row}");
                assert_eq!(row["costUsd"], 0.5, "{key} {row}");
                assert_eq!(row["durationMs"], 2000, "{key} {row}");
                assert_eq!(row["usageJson"]["inputTokens"], 7, "{key} {row}");
                let text = row.to_string();
                assert!(!text.contains("Secret words"), "{key} {row}");
                assert!(!text.contains(&secret.to_string()), "{key} {row}");
            }
            for (method, tail) in [("GET", ""), ("GET", "/events"), ("POST", "/cancel")] {
                let path = format!("/api/heartbeat-runs/{id}{tail}");
                if readable {
                    if method == "GET" {
                        let (status, body) = w.send(method, &path, key, None).await;
                        assert_eq!(status, StatusCode::OK, "{key} {path} {body}");
                    }
                    continue;
                }
                let hidden = w.send(method, &path, key, None).await;
                let missing = w.send(method, &format!("{nowhere}{tail}"), key, None).await;
                assert_eq!(hidden, missing, "{key} {method} {path}");
                assert_eq!(hidden.0, StatusCode::NOT_FOUND, "{key} {method} {path}");
            }
        }
        let tasks = format!("/api/heartbeat-runs/{}/issues", runs[2]);
        assert_eq!(w.ids(&tasks, key).await.len(), usize::from(readable[2]));
    }
    // Entries are filtered before the limit: a page is never short.
    let activity = format!("/api/companies/{}/activity", w.company);
    let (_, all) = w.send("GET", &activity, STRANGER, None).await;
    let text = all.to_string();
    assert!(text.contains(&open.to_string()), "{text}");
    assert!(!text.contains(&secret.to_string()), "{text}");
    assert!(!text.contains(&vault.to_string()), "{text}");
    let (_, one) = w
        .send("GET", &format!("{activity}?limit=1"), STRANGER, None)
        .await;
    assert_eq!(one[0]["entityId"], json!(open), "{one}");
    let (_, all) = w.send("GET", &activity, ADMIN, None).await;
    for id in [secret, vault] {
        assert!(all.to_string().contains(&id.to_string()), "{all}");
    }
}

#[tokio::test]
async fn approvals_and_decisions_follow_the_tasks_they_concern() {
    let w = World::new().await;
    let (open, secret) = (w.task("Open", None).await, w.private_task().await);
    let company = w.company.to_string();
    // Linked to a task, naming one, naming one that is gone, or neither.
    let gone = Uuid::now_v7();
    let mut approvals = Vec::new();
    for (payload, linked) in [
        (json!({}), None),
        (json!({}), Some(open)),
        (json!({ "issueId": secret }), Some(open)),
        (json!({ "sourceIssueId": secret }), None),
        (json!({}), Some(secret)),
        (json!({ "issueId": gone }), None),
    ] {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO approvals (id, company_id, type, status, payload, created_at, updated_at) \
             VALUES (?, ?, 'request_board_approval', 'pending', ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(&company)
        .bind(payload.to_string())
        .bind(STAMP)
        .bind(STAMP)
        .execute(w.store.pool())
        .await
        .unwrap();
        if let Some(issue) = linked {
            sqlx::query(
                "INSERT INTO issue_approvals (issue_id, approval_id, company_id, created_at) \
                 VALUES (?, ?, ?, ?)",
            )
            .bind(issue.to_string())
            .bind(id.to_string())
            .bind(&company)
            .bind(STAMP)
            .execute(w.store.pool())
            .await
            .unwrap();
        }
        approvals.push(id);
    }
    // A decision from the open task, one that would change the secret
    // one, and one from the secret task.
    let run = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(run.to_string())
    .bind(&company)
    .bind(w.agent.to_string())
    .bind(STAMP)
    .bind(STAMP)
    .execute(w.store.pool())
    .await
    .unwrap();
    let mut decisions = Vec::new();
    for (origin, target) in [(open, open), (open, secret), (secret, open)] {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO decisions (id, company_id, origin_agent_id, origin_issue_id, \
             origin_run_id, title, body, options_json, expires_at, signed_spec, \
             target_snapshots_json, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'Choose', 'Why', '[]', '2999-01-01T00:00:00.000Z', 'x', '{}', ?, ?)",
        )
        .bind(id.to_string())
        .bind(&company)
        .bind(w.agent.to_string())
        .bind(origin.to_string())
        .bind(run.to_string())
        .bind(STAMP)
        .bind(STAMP)
        .execute(w.store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO decision_target_issues (decision_id, issue_id, company_id) VALUES (?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(target.to_string())
        .bind(&company)
        .execute(w.store.pool())
        .await
        .unwrap();
        decisions.push(id);
    }
    let nowhere = Uuid::now_v7();
    for (key, seen_approvals, seen_decisions) in [
        (OWNER, 5, vec![true, true, true]),
        (ADMIN, 5, vec![true, true, true]),
        (STRANGER, 2, vec![true, false, false]),
    ] {
        let mut listed = w
            .ids(&format!("/api/companies/{company}/approvals"), key)
            .await;
        listed.sort();
        let expected: Vec<String> = approvals[..seen_approvals]
            .iter()
            .map(Uuid::to_string)
            .collect();
        assert_eq!(listed, expected, "{key}");
        for (at, id) in approvals.iter().enumerate() {
            for (method, tail, body) in [
                ("GET", "", None),
                ("GET", "/issues", None),
                ("GET", "/comments", None),
                ("POST", "/comments", Some(json!({ "body": "Hello" }))),
                ("POST", "/approve", Some(json!({}))),
            ] {
                let readable = at < seen_approvals;
                if readable && method == "POST" {
                    continue;
                }
                let path = format!("/api/approvals/{id}{tail}");
                let (status, answer) = w.send(method, &path, key, body.clone()).await;
                if readable {
                    assert_eq!(status, StatusCode::OK, "{key} {path} {answer}");
                    continue;
                }
                let missing = format!("/api/approvals/{nowhere}{tail}");
                let missing = w.send(method, &missing, key, body).await;
                assert_eq!((status, answer), missing, "{key} {method} {at} {tail}");
                assert_eq!(status, StatusCode::NOT_FOUND, "{key} {method} {at} {tail}");
            }
        }
        // The open task shows only the approvals its reader may open.
        let linked = w.ids(&format!("/api/issues/{open}/approvals"), key).await;
        let expected = if key == STRANGER { 1 } else { 2 };
        assert_eq!(linked.len(), expected, "{key}");

        let listed = w
            .ids(&format!("/api/companies/{company}/decisions"), key)
            .await;
        for (id, readable) in decisions.iter().zip(seen_decisions) {
            assert_eq!(listed.contains(&id.to_string()), readable, "{key} {id}");
            let read = w
                .send("GET", &format!("/api/decisions/{id}"), key, None)
                .await;
            if readable {
                assert_eq!(read.0, StatusCode::OK, "{key} {id} {}", read.1);
            } else {
                let missing = format!("/api/decisions/{nowhere}");
                assert_eq!(read, w.send("GET", &missing, key, None).await, "{key}");
                assert_eq!(read.0, StatusCode::NOT_FOUND, "{key}");
            }
        }
    }
    // Unlinking a hidden approval neither changes nor admits anything.
    let link = format!("/api/issues/{open}/approvals/{}", approvals[2]);
    let (status, _) = w.send("DELETE", &link, STRANGER, None).await;
    assert_eq!(status, StatusCode::OK);
    let linked = w.ids(&format!("/api/issues/{open}/approvals"), OWNER).await;
    assert_eq!(linked.len(), 2);
}

#[tokio::test]
async fn cases_and_routines_follow_what_they_were_made_from() {
    let w = World::new().await;
    w.store
        .set_instance_experimental(&json!({ "enableCases": true }))
        .await
        .unwrap();
    let secret = w.private_task().await;
    let vault = w.private_project().await;
    let cases = format!("/api/companies/{}/cases", w.company);
    let create = async |key: &'static str, body: Value| -> Uuid {
        let (status, body) = w.send("POST", &cases, key, Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{key} {body}");
        body["id"].as_str().unwrap().parse().unwrap()
    };
    let case = |title: &str| json!({ "caseType": "bug", "title": title, "key": title });
    let plain = create(OWNER, case("Plain")).await;
    let from_task = create(OWNER, case("From task")).await;
    let mut body = case("From project");
    body["projectId"] = json!(vault);
    let from_project = create(ADMIN, body).await;
    // A case that passes through the project keeps it as a source.
    let moved = create(ADMIN, case("Moved")).await;
    for project in [json!(vault), Value::Null] {
        let path = format!("/api/cases/{moved}");
        let body = Some(json!({ "projectId": project }));
        let (status, body) = w.send("PATCH", &path, ADMIN, body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    // Working on a task makes it a source; mentioning it does not.
    for (id, role) in [(from_task, "work"), (plain, "reference")] {
        let link = json!({ "issueId": secret, "role": role });
        let path = format!("/api/cases/{id}/links");
        let (status, body) = w.send("POST", &path, OWNER, Some(link.clone())).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        // Nobody links a task they cannot read.
        let (status, _) = w.send("POST", &path, STRANGER, Some(link)).await;
        assert!(status.is_client_error(), "{status}");
    }
    let nowhere = Uuid::now_v7();
    for (key, readable) in [
        (ADMIN, vec![plain, from_task, from_project, moved]),
        (OWNER, vec![plain, from_task]),
        (STRANGER, vec![plain]),
    ] {
        let mut listed = w.ids(&cases, key).await;
        listed.sort();
        let expected: Vec<String> = readable.iter().map(Uuid::to_string).collect();
        assert_eq!(listed, expected, "{key}");
        let (_, activity) = w
            .send(
                "GET",
                &format!("/api/companies/{}/activity", w.company),
                key,
                None,
            )
            .await;
        for id in [plain, from_task, from_project, moved] {
            for (method, tail, body) in [
                ("GET", "", None),
                ("GET", "/events", None),
                ("PATCH", "", Some(json!({ "title": "Changed" }))),
            ] {
                let path = format!("/api/cases/{id}{tail}");
                if readable.contains(&id) {
                    if method == "GET" {
                        let (status, body) = w.send(method, &path, key, None).await;
                        assert_eq!(status, StatusCode::OK, "{key} {path} {body}");
                    }
                    continue;
                }
                assert!(!activity.to_string().contains(&id.to_string()), "{key}");
                let hidden = w.send(method, &path, key, body.clone()).await;
                let missing = format!("/api/cases/{nowhere}{tail}");
                assert_eq!(hidden, w.send(method, &missing, key, body).await);
                assert_eq!(hidden.0, StatusCode::NOT_FOUND, "{key} {method} {tail}");
            }
        }
    }
    let (_, shown) = w
        .send("GET", &format!("/api/cases/{plain}"), STRANGER, None)
        .await;
    assert_eq!(shown["links"], json!([]), "{shown}");
    // Its key does not reach a hidden case either.
    let (status, body) = w
        .send("POST", &cases, STRANGER, Some(case("From task")))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let routines = format!("/api/companies/{}/routines", w.company);
    let routine = json!({ "title": "Weekly", "projectId": vault });
    let (status, _) = w
        .send("POST", &routines, STRANGER, Some(routine.clone()))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, made) = w.send("POST", &routines, ADMIN, Some(routine)).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(made["projectId"], json!(vault));
    let id = made["id"].as_str().unwrap();
    sqlx::query(
        "INSERT INTO routine_runs (id, company_id, routine_id, source, triggered_at, \
         linked_issue_id, created_at, updated_at) VALUES ('run', ?, ?, 'manual', ?, ?, ?, ?)",
    )
    .bind(w.company.to_string())
    .bind(id)
    .bind(STAMP)
    .bind(secret.to_string())
    .bind(STAMP)
    .bind(STAMP)
    .execute(w.store.pool())
    .await
    .unwrap();
    for (key, project, task) in [
        (ADMIN, true, true),
        (OWNER, false, true),
        (STRANGER, false, false),
    ] {
        for path in [
            routines.clone(),
            format!("/api/routines/{id}"),
            format!("/api/routines/{id}/revisions"),
        ] {
            let (status, body) = w.send("GET", &path, key, None).await;
            assert_eq!(status, StatusCode::OK, "{key} {body}");
            assert!(body.to_string().contains("Weekly"), "{key} {body}");
            let named = body.to_string().contains(&vault.to_string());
            assert_eq!(named, project, "{key} {path} {body}");
        }
        let runs = format!("/api/routines/{id}/runs");
        let (_, runs) = w.send("GET", &runs, key, None).await;
        let linked = runs[0]["linkedIssueId"] == json!(secret);
        assert_eq!(linked, task, "{key} {runs}");
    }
    // Its history is for whoever manages it: people, or its own agent.
    let history = format!("/api/routines/{id}/revisions");
    let (status, _) = w.send("GET", &history, AGENT, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_trigger_is_changed_only_by_who_manages_its_routine() {
    let w = World::new().await;
    w.plain_member().await;
    let routines = format!("/api/companies/{}/routines", w.company);
    let (_, made) = w
        .send("POST", &routines, ADMIN, Some(json!({ "title": "Weekly" })))
        .await;
    let routine = made["id"].as_str().unwrap().to_owned();
    let triggers = format!("/api/routines/{routine}/triggers");
    let webhook = json!({ "kind": "webhook", "signingMode": "bearer" });
    let (status, made) = w
        .send("POST", &triggers, ADMIN, Some(webhook.clone()))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let id = made["id"].as_str().unwrap().to_owned();
    let calls = |id: &str| {
        let one = format!("/api/routine-triggers/{id}");
        [
            ("PATCH", one.clone(), Some(json!({ "enabled": false }))),
            ("POST", format!("{one}/rotate-secret"), Some(json!({}))),
            ("DELETE", one, None),
        ]
    };
    let state = async || -> (i64, i64, String) {
        sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM routine_revisions), \
             (SELECT COUNT(*) FROM activity_log), \
             (SELECT updated_at FROM routine_triggers)",
        )
        .fetch_one(w.store.pool())
        .await
        .unwrap()
    };
    let before = state().await;
    // Someone who may not assign tasks, and an agent the routine is not for.
    for key in [PLAIN, VIEWER, AGENT] {
        for (method, path, body) in calls(&id) {
            let (status, body) = w.send(method, &path, key, body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{key} {method} {body}");
        }
        let (status, _) = w.send("POST", &triggers, key, Some(webhook.clone())).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{key}");
    }
    // To someone of another company it is not there.
    let elsewhere = w.store.create_company("Other", "OTH").await.unwrap().id;
    let outsider = "privacy-outsider-key";
    let user = w
        .store
        .create_user(outsider, "outsider@example.test", None)
        .await
        .unwrap()
        .id;
    w.store
        .ensure_membership(elsewhere, "user", &user.to_string(), Some("owner"))
        .await
        .unwrap();
    let hash = hash_agent_key(outsider);
    w.store
        .create_board_key(user, Some(elsewhere), outsider, &hash, None, None, None)
        .await
        .unwrap();
    let missing = calls(&Uuid::now_v7().to_string());
    for (real, none) in calls(&id).into_iter().zip(missing) {
        let hidden = w.send(real.0, &real.1, outsider, real.2).await;
        assert_eq!(hidden.0, StatusCode::NOT_FOUND, "{}", real.0);
        assert_eq!(hidden, w.send(none.0, &none.1, outsider, none.2).await);
    }
    assert_eq!(state().await, before);

    // Whoever may not assign may pause the routine, but not start it.
    let one = format!("/api/routines/{routine}");
    for (status, answer) in [
        ("paused", StatusCode::OK),
        ("active", StatusCode::FORBIDDEN),
    ] {
        let (got, body) = w
            .send("PATCH", &one, PLAIN, Some(json!({ "status": status })))
            .await;
        assert_eq!(got, answer, "{body}");
    }
    // The routine's own agent, and a member who may assign.
    let agent = w.agent.to_string();
    w.exec(
        "UPDATE routines SET assignee_agent_id = ? WHERE id = ?",
        &[&agent, &routine],
    )
    .await;
    let (status, body) = w
        .send(
            "PATCH",
            &format!("/api/routine-triggers/{id}"),
            AGENT,
            Some(json!({ "label": "Mine" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for (method, path, body) in calls(&id) {
        let (status, body) = w.send(method, &path, STRANGER, body).await;
        assert!(status.is_success(), "{method} {status} {body}");
    }
}

#[tokio::test]
async fn a_restore_puts_work_only_where_its_caller_can_look() {
    let w = World::new().await;
    w.plain_member().await;
    let (secret, vault) = (w.private_task().await, w.private_project().await);
    let routines = format!("/api/companies/{}/routines", w.company);
    let (_, made) = w
        .send("POST", &routines, ADMIN, Some(json!({ "title": "Weekly" })))
        .await;
    let routine = made["id"].as_str().unwrap().to_owned();
    let one = format!("/api/routines/{routine}");
    let agent = w.agent.to_string();
    // A revision in the private project, one under the private task, one
    // for the agent, and the last one in the open and for nobody.
    let mut revisions = Vec::new();
    for (sql, value, title) in [
        (
            "UPDATE routines SET project_id = ? WHERE id = ?",
            vault.to_string(),
            "One",
        ),
        (
            "UPDATE routines SET project_id = NULL, parent_issue_id = ? WHERE id = ?",
            secret.to_string(),
            "Two",
        ),
        (
            "UPDATE routines SET parent_issue_id = NULL, assignee_agent_id = ? WHERE id = ?",
            agent.clone(),
            "One",
        ),
        (
            "UPDATE routines SET assignee_agent_id = NULLIF(assignee_agent_id, ?) WHERE id = ?",
            agent.clone(),
            "Two",
        ),
    ] {
        w.exec(sql, &[&value, &routine]).await;
        let (code, body) = w
            .send("PATCH", &one, ADMIN, Some(json!({ "title": title })))
            .await;
        assert_eq!(code, StatusCode::OK, "{body}");
        let (_, history) = w
            .send("GET", &format!("{one}/revisions"), ADMIN, None)
            .await;
        let id = history[0]["id"].as_str().unwrap();
        revisions.push(format!("{one}/revisions/{id}/restore"));
    }
    let [project, task, own, _] = &revisions[..] else {
        panic!("four revisions");
    };
    let count = async || -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM routine_revisions")
            .fetch_one(w.store.pool())
            .await
            .unwrap()
    };
    let before = count().await;
    for (path, key, answer) in [
        (project, STRANGER, StatusCode::NOT_FOUND),
        (project, OWNER, StatusCode::NOT_FOUND),
        (task, STRANGER, StatusCode::NOT_FOUND),
        (own, VIEWER, StatusCode::FORBIDDEN),
        (own, PLAIN, StatusCode::FORBIDDEN),
        (own, AGENT, StatusCode::FORBIDDEN),
    ] {
        let (status, body) = w.send("POST", path, key, Some(json!({}))).await;
        assert_eq!(status, answer, "{key} {body}");
        let told = body.to_string();
        assert!(!told.contains(&vault.to_string()) && !told.contains(&secret.to_string()));
    }
    assert_eq!(count().await, before);
    // Whoever can look may.
    for (path, key) in [(task, OWNER), (project, ADMIN), (own, STRANGER)] {
        let (status, body) = w.send("POST", path, key, Some(json!({}))).await;
        assert_eq!(status, StatusCode::OK, "{key} {body}");
    }
    // The last one could not see the project it was in, so it is still there.
    let (_, now) = w.send("GET", &one, ADMIN, None).await;
    assert_eq!(now["projectId"], json!(vault), "{now}");
    assert_eq!(now["assigneeAgentId"], json!(agent));
    // The agent has the routine now, and may not hand it on.
    let (status, body) = w.send("POST", task, AGENT, Some(json!({}))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test]
async fn a_routine_is_changed_by_those_who_may() {
    let w = World::new().await;
    w.plain_member().await;
    let (secret, vault) = (w.private_task().await, w.private_project().await);
    let second = w
        .store
        .create_agent(
            w.company,
            "Second",
            AgentRole::Engineer,
            &AdapterType::new("process").unwrap(),
            &json!({}),
            None,
            false,
        )
        .await
        .unwrap()
        .id;
    let routines = format!("/api/companies/{}/routines", w.company);
    let mine = json!({ "title": "Weekly", "description": "Look", "assigneeAgentId": w.agent });
    // An agent makes routines for itself only, a viewer none.
    let others = json!({ "title": "Weekly", "assigneeAgentId": second });
    for (key, body) in [(AGENT, &others), (PLAIN, &mine)] {
        let (status, body) = w.send("POST", &routines, key, Some(body.clone())).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{key} {body}");
    }
    let (status, made) = w.send("POST", &routines, ADMIN, Some(mine)).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(made["description"], "Look");
    let one = format!("/api/routines/{}", made["id"].as_str().unwrap());
    let patch = async |key: &str, body: Value| w.send("PATCH", &one, key, Some(body)).await;
    let refused = async |cases: Vec<(&str, Value, StatusCode)>| {
        for (key, body, answer) in cases {
            let (status, told) = patch(key, body.clone()).await;
            assert_eq!(status, answer, "{key} {body} {told}");
        }
    };
    let (forbidden, invalid) = (StatusCode::FORBIDDEN, StatusCode::UNPROCESSABLE_ENTITY);
    let owner = w.owner.to_string();
    let daily = json!({ "schedule": { "cronExpression": "0 9 * * *" } });

    refused(vec![
        (PLAIN, json!({ "assigneeAgentId": second }), forbidden),
        (PLAIN, daily.clone(), forbidden),
        (PLAIN, json!({ "responsibleUserId": owner }), forbidden),
        // The agent's own routine, but it works for somebody else.
        (AGENT, json!({ "responsibleUserId": owner }), forbidden),
        (AGENT, json!({ "assigneeAgentId": second }), forbidden),
        (STRANGER, json!({ "title": "x".repeat(201) }), invalid),
        (STRANGER, json!({ "priority": "whenever" }), invalid),
        (
            STRANGER,
            json!({ "assigneeAgentId": Uuid::now_v7() }),
            invalid,
        ),
        (
            STRANGER,
            json!({ "responsibleUserId": Uuid::now_v7() }),
            invalid,
        ),
        (
            STRANGER,
            json!({ "concurrencyPolicy": "sometimes" }),
            invalid,
        ),
        (STRANGER, json!({ "catchUpPolicy": "sometimes" }), invalid),
        (
            STRANGER,
            json!({ "schedule": { "cronExpression": "0 9 * * *", "timezone": "Mars/Olympus" } }),
            invalid,
        ),
        (
            STRANGER,
            json!({ "activityGatePolicy": "sometimes" }),
            invalid,
        ),
        (STRANGER, json!({ "activityGateScope": "world" }), invalid),
        (
            STRANGER,
            json!({ "variables": [{ "name": "1x" }] }),
            invalid,
        ),
        // Nobody here has a time zone saved.
        (STRANGER, daily.clone(), invalid),
        (
            STRANGER,
            json!({ "projectId": vault }),
            StatusCode::NOT_FOUND,
        ),
        (
            STRANGER,
            json!({ "parentIssueId": secret }),
            StatusCode::NOT_FOUND,
        ),
        (
            STRANGER,
            json!({ "title": "Late", "baseRevisionId": Uuid::now_v7() }),
            StatusCode::CONFLICT,
        ),
    ])
    .await;
    let (_, now) = w.send("GET", &one, ADMIN, None).await;
    assert_eq!(now["latestRevisionNumber"], 1, "{now}");
    assert_eq!(now["title"], "Weekly");

    // The fields, with what did not change left out of the history.
    let fields = json!({
        "title": " Monthly ",
        "description": "Look twice",
        "priority": "high",
        "concurrencyPolicy": "always_enqueue",
        "catchUpPolicy": "enqueue_missed_with_cap",
        "activityGatePolicy": "require_external_activity",
        "activityGateScope": "project",
        "baseRevisionId": now["latestRevisionId"],
    });
    let (status, body) = patch(PLAIN, fields).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["title"], "Monthly");
    assert_eq!(body["priority"], "high");
    assert_eq!(body["concurrencyPolicy"], "always_enqueue");
    assert_eq!(body["catchUpPolicy"], "enqueue_missed_with_cap");
    assert_eq!(body["activityGatePolicy"], "require_external_activity");
    assert_eq!(body["activityGateScope"], "project");
    assert_eq!(body["latestRevisionNumber"], 2);
    let (_, body) = patch(PLAIN, json!({ "title": "Monthly" })).await;
    assert_eq!(body["latestRevisionNumber"], 2);

    // One schedule at a time, in the zone of the person it is for.
    let zoned = json!({ "schedule": { "cronExpression": "0 9 * * *", "timezone": "UTC" } });
    let (status, body) = patch(AGENT, zoned).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let extra = json!({ "kind": "schedule", "cronExpression": "0 12 * * *" });
    let triggers = format!("{one}/triggers");
    let (status, body) = w.send("POST", &triggers, STRANGER, Some(extra)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    // On the clock of its zone, which nobody can make up.
    let tokyo =
        |zone: &str| json!({ "kind": "schedule", "cronExpression": "0 9 1 1 *", "timezone": zone });
    let (status, body) = w
        .send("POST", &triggers, STRANGER, Some(tokyo("Mars/Olympus")))
        .await;
    assert_eq!(status, invalid, "{body}");
    let (status, body) = w
        .send("POST", &triggers, STRANGER, Some(tokyo("Asia/Tokyo")))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert!(
        body["nextRunAt"]
            .as_str()
            .unwrap()
            .ends_with("-01-01T00:00:00Z"),
        "{body}"
    );
    let own = format!("/api/routine-triggers/{}", body["id"].as_str().unwrap());
    let zone = |zone: &str| json!({ "timezone": zone });
    let (status, _) = w
        .send("PATCH", &own, STRANGER, Some(zone("Mars/Olympus")))
        .await;
    assert_eq!(status, invalid);
    let (status, body) = w.send("PATCH", &own, STRANGER, Some(zone("UTC"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let next = body["nextRunAt"].as_str().unwrap();
    assert!(next.contains("-01-01T09:00:00"), "{body}");
    let (status, _) = w.send("DELETE", &own, STRANGER, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let later = json!({ "schedule": { "cronExpression": "0 17 * * *" } });
    let (status, body) = patch(STRANGER, later).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let times = async || {
        let (_, shown) = w.send("GET", &one, STRANGER, None).await;
        let rows = shown["triggers"].as_array().unwrap().clone();
        rows.iter()
            .map(|row| (row["cronExpression"].clone(), row["enabled"].clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        times().await,
        [
            (json!("0 17 * * *"), json!(true)),
            (json!("0 12 * * *"), json!(false))
        ]
    );
    let (status, _) = patch(STRANGER, json!({ "schedule": null })).await;
    assert_eq!(status, StatusCode::OK);
    assert!(times().await.iter().all(|(_, on)| on == false));

    // Handed to another agent, and for the owner. The first agent carries
    // the owner's name, which is not enough to manage it.
    let on = json!({ "responsibleUserId": owner, "assigneeAgentId": second });
    let (status, body) = patch(STRANGER, on).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    refused(vec![
        (AGENT, json!({ "title": "Mine" }), forbidden),
        (LABELLED, json!({ "title": "Mine" }), forbidden),
    ])
    .await;
    // Nor is a run that works for them on a task they did not make. One on
    // their own task, or that their message woke, may do what they may.
    let theirs = w.task("Ask", None).await;
    let others = w.task("Other", None).await;
    w.exec(
        "UPDATE issues SET created_by_user_id = NULL WHERE id = ?",
        &[&others.to_string()],
    )
    .await;
    let mut runs = Vec::new();
    for task in [theirs, others] {
        let run = w.run_on(task).await;
        w.exec(
            "UPDATE heartbeat_runs SET responsible_user_id = ? WHERE id = ?",
            &[&owner, &run.to_string()],
        )
        .await;
        runs.push((run, w.run_token(run).await));
    }
    let by_run = async |index: usize, body: Value| {
        let (_, (router, token)) = &runs[index];
        let request = Request::builder()
            .method("PATCH")
            .uri(&one)
            .header("host", "localhost")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        router.clone().oneshot(request).await.unwrap().status()
    };
    let words = json!({ "description": "For them" });
    assert_eq!(by_run(1, words.clone()).await, forbidden);
    assert_eq!(by_run(0, words.clone()).await, StatusCode::OK);
    let back = json!({ "assigneeAgentId": second, "priority": "low" });
    assert_eq!(by_run(0, back).await, StatusCode::OK);
    let (run, comment, wake) = (runs[1].0, Uuid::now_v7(), Uuid::now_v7());
    for sql in [
        "INSERT INTO agent_wakeup_requests (id, company_id, agent_id, source, status, \
         requested_at, created_at, updated_at) VALUES (?1, ?2, ?3, 'test', 'claimed', ?6, ?6, ?6)",
        "INSERT INTO issue_comments (id, company_id, issue_id, author_user_id, body, \
         created_at, updated_at) VALUES (?4, ?2, ?5, ?7, 'Please', ?6, ?6)",
        "INSERT INTO queued_comments (company_id, issue_id, queue_id, comment_id, position, \
         created_at) VALUES (?2, ?5, ?1, ?4, 0, ?6)",
        "UPDATE heartbeat_runs SET wakeup_request_id = ?1 WHERE id = ?8",
    ] {
        let values = [
            wake.to_string(),
            w.company.to_string(),
            w.agent.to_string(),
            comment.to_string(),
            others.to_string(),
            STAMP.to_owned(),
            owner.clone(),
            run.to_string(),
        ];
        let used = (1..=8).rev().find(|n| sql.contains(&format!("?{n}")));
        let mut query = sqlx::query(sql);
        for value in values.into_iter().take(used.unwrap()) {
            query = query.bind(value);
        }
        query.execute(w.store.pool()).await.unwrap();
    }
    assert_eq!(by_run(1, words.clone()).await, StatusCode::OK);
    // A run an agent asked for is not directed by whoever made its task.
    let asked = Uuid::now_v7().to_string();
    w.exec(
        "INSERT INTO agent_wakeup_requests (id, company_id, agent_id, source, status, \
         requested_by_actor_type, requested_at, created_at, updated_at) \
         VALUES (?1, ?2, ?3, 'test', 'claimed', 'agent', ?4, ?4, ?4)",
        &[&asked, &w.company.to_string(), &w.agent.to_string(), STAMP],
    )
    .await;
    let bind = "UPDATE heartbeat_runs SET wakeup_request_id = NULLIF(?, '') WHERE id = ?";
    w.exec(bind, &[&asked, &runs[0].0.to_string()]).await;
    assert_eq!(by_run(0, words.clone()).await, forbidden);
    w.exec(bind, &["", &runs[0].0.to_string()]).await;
    assert_eq!(by_run(0, words.clone()).await, StatusCode::OK);
    w.exec(
        "UPDATE company_memberships SET status = 'suspended' WHERE principal_id = ?",
        &[&owner],
    )
    .await;
    assert_ne!(by_run(0, json!({ "title": "Mine" })).await, StatusCode::OK);
    w.exec(
        "UPDATE company_memberships SET status = 'active' WHERE principal_id = ?",
        &[&owner],
    )
    .await;

    // Nobody to do the work: it waits.
    let (_, body) = patch(STRANGER, json!({ "assigneeAgentId": null })).await;
    assert_eq!(body["status"], "paused", "{body}");
    refused(vec![(STRANGER, json!({ "status": "active" }), invalid)]).await;
    let on = json!({ "assigneeAgentId": w.agent, "status": "active" });
    let (status, body) = patch(STRANGER, on).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A place that is hidden from whoever saves the routine stays.
    let places = json!({ "projectId": vault, "parentIssueId": secret });
    let (status, body) = patch(ADMIN, places).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let blind = json!({ "projectId": null, "parentIssueId": null, "title": "Yearly" });
    let (status, body) = patch(STRANGER, blind).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["projectId"].is_null() && body["parentIssueId"].is_null());
    let (_, body) = w.send("GET", &one, ADMIN, None).await;
    assert_eq!(body["title"], "Yearly");
    assert_eq!(body["projectId"], json!(vault));
    assert_eq!(body["parentIssueId"], json!(secret));

    // Its task carries what it says, where it says.
    let run_path = format!("{one}/run");
    let (status, _) = w.send("POST", &run_path, PLAIN, None).await;
    assert_eq!(status, forbidden);
    let (status, body) = w.send("POST", &run_path, ADMIN, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let made: (Option<String>, Option<String>) =
        sqlx::query_as("SELECT parent_id, description FROM issues WHERE id = ?")
            .bind(body["issueId"].as_str().unwrap().to_owned())
            .fetch_one(w.store.pool())
            .await
            .unwrap();
    assert_eq!(
        made,
        (Some(secret.to_string()), Some("For them".to_owned()))
    );
    // It works for whoever started it, unless they cannot look there.
    let person = async |email: String| -> String {
        sqlx::query_scalar("SELECT id FROM \"user\" WHERE email = ?")
            .bind(email)
            .fetch_one(w.store.pool())
            .await
            .unwrap()
    };
    let latest = async || -> (Option<String>, Option<String>) {
        sqlx::query_as(
            "SELECT r.responsible_user_id, CASE WHEN i.created_by_user_id = \
             i.responsible_user_id THEN i.created_by_user_id END FROM routine_runs r \
             JOIN issues i ON i.id = r.linked_issue_id ORDER BY r.created_at DESC, r.id DESC LIMIT 1",
        )
        .fetch_one(w.store.pool())
        .await
        .unwrap()
    };
    let admin = person("admin@example.test".to_owned()).await;
    let stranger = person(format!("{STRANGER}@example.test")).await;
    assert_eq!(latest().await, (Some(admin.clone()), Some(admin)));
    let (status, body) = w.send("POST", &run_path, STRANGER, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert!(body["issueId"].is_null(), "{body}");
    assert_eq!(latest().await, (Some(owner.clone()), None));
    let open = json!({ "projectId": null, "parentIssueId": null });
    let (status, _) = patch(ADMIN, open).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = w.send("POST", &run_path, STRANGER, None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(latest().await, (Some(stranger.clone()), Some(stranger)));
    patch(STRANGER, json!({ "status": "archived" })).await;
    let (status, _) = w.send("POST", &run_path, STRANGER, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let filed: Vec<(String, i64)> = sqlx::query_as(
        "SELECT action, COUNT(*) FROM activity_log WHERE action IN ('routine.created', \
         'routine.updated', 'routine.trigger_created', 'routine.run_triggered') \
         GROUP BY action ORDER BY action",
    )
    .fetch_all(w.store.pool())
    .await
    .unwrap();
    assert_eq!(filed[0], ("routine.created".to_owned(), 1));
    assert_eq!(filed[1], ("routine.run_triggered".to_owned(), 3));
    assert_eq!(filed[2], ("routine.trigger_created".to_owned(), 2));
    assert_eq!(filed[3].0, "routine.updated");
}

/// A routine that waits for something to happen: what people and other work
/// do counts, what its own agent does on its task does not.
#[tokio::test]
async fn what_people_do_is_news_to_a_waiting_routine() {
    let w = World::new().await;
    let company = format!("/api/companies/{}", w.company);
    let waiting = json!({
        "title": "Look",
        "assigneeAgentId": w.agent,
        "activityGatePolicy": "require_external_activity",
    });
    let (status, made) = w
        .send("POST", &format!("{company}/routines"), ADMIN, Some(waiting))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let routine: Uuid = made["id"].as_str().unwrap().parse().unwrap();
    let (status, run) = w
        .send("POST", &format!("/api/routines/{routine}/run"), ADMIN, None)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    let own: Uuid = run["issueId"].as_str().unwrap().parse().unwrap();
    // Whether something was new, which is then old.
    let news = async || -> Vec<(String, Option<String>)> {
        let until = paperclip_domain::now() + time::Duration::seconds(1);
        let quiet = w.store.routine_quiet_since(w.company, routine, until);
        let quiet = quiet.await.unwrap().is_some();
        let filed: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT action, run_id FROM activity_log WHERE created_at > ? ORDER BY created_at, id",
        )
        .bind(STAMP)
        .fetch_all(w.store.pool())
        .await
        .unwrap();
        w.exec("UPDATE activity_log SET created_at = ?", &[STAMP])
            .await;
        assert!(quiet || !filed.is_empty());
        if quiet { Vec::new() } else { filed }
    };
    news().await;
    assert!(news().await.is_empty());

    let named = |body: &Value| body["id"].as_str().unwrap_or_default().to_owned();
    let happened = async |method: &str, path: &str, body: Option<Value>, action: &str| {
        let (status, answer) = w.send(method, path, ADMIN, body).await;
        assert!(status.is_success(), "{method} {path} {status} {answer}");
        let filed = news().await;
        let found = filed.iter().any(|(filed, _)| filed == action);
        assert!(found, "{method} {path} {action} {filed:?}");
        named(&answer)
    };
    for (kind, name) in [("goal", "title"), ("project", "name")] {
        let (all, first) = (format!("{company}/{kind}s"), Some(json!({ name: "First" })));
        let id = happened("POST", &all, first, &format!("{kind}.created")).await;
        let (one, next) = (format!("/api/{kind}s/{id}"), Some(json!({ name: "Next" })));
        happened("PATCH", &one, next, &format!("{kind}.updated")).await;
        happened("DELETE", &one, None, &format!("{kind}.deleted")).await;
    }
    let title = || Some(json!({ "title": "Fix it" }));
    let tasks = format!("{company}/issues");
    let task = happened("POST", &tasks, title(), "issue.created").await;
    let one = format!("/api/issues/{task}");
    let below = format!("{one}/children");
    happened("POST", &below, title(), "issue.child_created").await;
    let next = Some(json!({ "status": "in_review", "description": "Words" }));
    happened("PATCH", &one, next, "issue.updated").await;
    let next = Some(json!({ "title": "Fixed" }));
    happened("PUT", &format!("{one}/title"), next, "issue.updated").await;
    let words = Some(json!({ "body": "Secret words" }));
    let comments = format!("{one}/comments");
    let comment = happened("POST", &comments, words, "issue.comment_added").await;
    let comment = format!("{comments}/{comment}");
    happened("DELETE", &comment, None, "issue.comment_deleted").await;

    let next = Some(json!({ "assigneeAgentId": w.agent, "status": "todo" }));
    happened("PATCH", &one, next, "issue.updated").await;
    let mine = Some(json!({ "agentId": w.agent }));
    happened(
        "POST",
        &format!("{one}/checkout"),
        mine,
        "issue.checked_out",
    )
    .await;
    let ask = json!({ "type": "request_board_approval", "payload": {} });
    let approvals = format!("{company}/approvals");
    let asked = happened("POST", &approvals, Some(ask), "approval.created").await;
    let approve = format!("/api/approvals/{asked}/approve");
    happened("POST", &approve, None, "approval.approved").await;
    let agent = format!("/api/agents/{}", w.agent);
    let next = Some(json!({ "title": "Helper" }));
    happened("PATCH", &agent, next, "agent.updated").await;
    happened("POST", &format!("{agent}/pause"), None, "agent.paused").await;
    happened("POST", &format!("{agent}/resume"), None, "agent.resumed").await;

    // What changed is told, and the words are not.
    let told: Vec<(String, String)> =
        sqlx::query_as("SELECT action, details FROM activity_log WHERE entity_id = ? ORDER BY id")
            .bind(&task)
            .fetch_all(w.store.pool())
            .await
            .unwrap();
    assert!(told.iter().all(|(_, details)| {
        !details.contains("Fix") && !details.contains("ords\"") && !details.contains("Secret")
    }));
    let change = told.iter().find(|(action, _)| action == "issue.updated");
    let change: Value = serde_json::from_str(&change.unwrap().1).unwrap();
    assert_eq!(change["changes"]["status"]["to"], "in_review", "{change}");
    assert_eq!(
        change["_previous"]["status"],
        change["changes"]["status"]["from"]
    );
    assert_eq!(change["changedTexts"], json!(["description"]));

    // The agent on the routine's own task, and on another.
    let other = w.task("Other", None).await;
    w.exec(
        "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
        &[&w.agent.to_string(), &other.to_string()],
    )
    .await;
    for (task, counts) in [(own, false), (other, true)] {
        let run = w.run_on(task).await;
        let (router, token) = w.run_token(run).await;
        let below = json!({ "title": "Below" });
        let document = json!({ "body": "Text", "format": "markdown" });
        for (method, tail, body) in [
            ("POST", "comments", json!({ "body": "Done" })),
            ("POST", "children", below),
            ("PUT", "documents/plan", document),
        ] {
            let request = Request::builder()
                .method(method)
                .uri(format!("/api/issues/{task}/{tail}"))
                .header("host", "localhost")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let answer = router.clone().oneshot(request).await.unwrap();
            assert!(answer.status().is_success(), "{tail} {}", answer.status());
            let run = run.to_string();
            let filed: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM activity_log WHERE run_id = ? AND created_at > ?",
            )
            .bind(&run)
            .bind(STAMP)
            .fetch_one(w.store.pool())
            .await
            .unwrap();
            assert!(filed > 0, "{tail}");
            assert_eq!(!news().await.is_empty(), counts, "{tail}");
        }
    }
}

/// What somebody did is told on their page only to who may read it, and an
/// entry does not name the private place its task is in.
#[tokio::test]
async fn a_profile_does_not_tell_of_private_work() {
    let w = World::new().await;
    let (secret, vault) = (w.private_task().await, w.private_project().await);
    let open = w.task("Open", None).await;
    let parent = secret.to_string();
    w.exec(
        "UPDATE issues SET parent_id = ? WHERE id = ?",
        &[&parent, &open.to_string()],
    )
    .await;
    let page = format!("/api/companies/{}/users/{}/profile", w.company, w.owner);
    let count = |page: &Value| page["stats"][2]["activityCount"].as_i64().unwrap();
    let (status, before) = w.send("GET", &page, STRANGER, None).await;
    assert_eq!(status, StatusCode::OK, "{before}");
    for (method, path, body) in [
        (
            "PATCH",
            format!("/api/issues/{secret}"),
            json!({ "status": "in_review" }),
        ),
        (
            "POST",
            format!("/api/issues/{secret}/comments"),
            json!({ "body": "Hush" }),
        ),
    ] {
        let (status, body) = w.send(method, &path, OWNER, Some(body)).await;
        assert!(status.is_success(), "{body}");
    }
    let (_, own) = w.send("GET", &page, OWNER, None).await;
    assert!(own["recentActivity"].to_string().contains(&parent), "{own}");
    let (_, after) = w.send("GET", &page, STRANGER, None).await;
    assert_eq!(after["recentActivity"], before["recentActivity"]);
    assert_eq!(count(&after), count(&before));
    assert_eq!(after["daily"], before["daily"]);

    // On an open task, all but where it is.
    let details = json!({ "parentId": secret, "projectId": vault, "status": "todo" });
    let owner = w.owner.to_string();
    let (kind, id) = ("issue", open.to_string());
    w.store
        .log_activity(
            w.company,
            "user",
            &owner,
            "issue.created",
            kind,
            &id,
            None,
            None,
            &details,
        )
        .await
        .unwrap();
    let feed = format!("/api/issues/{open}/activity");
    for (key, readable) in [(ADMIN, true), (STRANGER, false)] {
        let (_, shown) = w.send("GET", &page, key, None).await;
        let told = shown["recentActivity"].as_array().unwrap();
        let row = told.iter().find(|row| row["entityId"] == json!(open));
        assert!(row.unwrap().get("details").is_none(), "{key} {shown}");
        let (_, listed) = w.send("GET", &feed, key, None).await;
        let rows = listed.as_array().unwrap();
        let row = rows.iter().find(|row| row["entityId"] == json!(open));
        let details = &row.unwrap()["details"];
        assert_eq!(details["status"], "todo", "{key} {details}");
        for place in ["parentId", "projectId"] {
            assert_eq!(details[place].is_string(), readable, "{key} {details}");
        }
    }
}

/// An entry somebody made up does not keep a person from their work.
#[tokio::test]
async fn a_made_up_entry_breaks_no_inbox() {
    let w = World::new().await;
    let open = w.task("Open", None).await;
    let company = format!("/api/companies/{}", w.company);
    for (entity, named) in [("nowhere", json!(open)), ("nowhere", json!(5))] {
        let entry = json!({
            "action": "test.happened",
            "entityType": "issue",
            "entityId": entity,
            "details": {
                "handledForUserId": w.owner,
                "receipt": { "outcome": "withdrawn", "issueId": named },
            },
        });
        let path = format!("{company}/activity");
        let (status, body) = w.send("POST", &path, AGENT, Some(entry)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let summaries = format!("issues/summaries?ids={open}&navigation=true");
    for path in ["inbox/mine", summaries.as_str()] {
        let path = format!("{company}/{path}");
        let (status, body) = w.send("GET", &path, OWNER, None).await;
        assert_eq!(status, StatusCode::OK, "{path} {body}");
        assert!(body.to_string().contains(&open.to_string()), "{body}");
    }
}

/// Saved before zones were looked at: it comes back, but turned off.
#[tokio::test]
async fn a_schedule_in_an_unknown_zone_is_restored_turned_off() {
    let w = World::new().await;
    let routines = format!("/api/companies/{}/routines", w.company);
    let new = json!({ "title": "Weekly", "assigneeAgentId": w.agent });
    let (_, made) = w.send("POST", &routines, ADMIN, Some(new)).await;
    let one = format!("/api/routines/{}", made["id"].as_str().unwrap());
    let daily = json!({ "kind": "schedule", "cronExpression": "0 9 * * *", "timezone": "UTC" });
    let (status, body) = w
        .send("POST", &format!("{one}/triggers"), ADMIN, Some(daily))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let mut revisions = Vec::new();
    for (zone, title) in [("Mars/Olympus", "One"), ("UTC", "Two")] {
        w.exec("UPDATE routine_triggers SET timezone = ?", &[zone])
            .await;
        let title = json!({ "title": title });
        let (status, body) = w.send("PATCH", &one, ADMIN, Some(title)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        revisions.push(body["latestRevisionId"].as_str().unwrap().to_owned());
    }
    for (revision, on) in revisions.iter().zip([false, true]) {
        let path = format!("{one}/revisions/{revision}/restore");
        let (status, body) = w.send("POST", &path, ADMIN, Some(json!({}))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (_, now) = w.send("GET", &one, ADMIN, None).await;
        let trigger = &now["triggers"][0];
        assert_eq!(trigger["enabled"], on, "{now}");
        assert_eq!(trigger["nextRunAt"].is_string(), on, "{now}");
    }
}

/// A routine says what to do in words with gaps, which a run fills in.
#[tokio::test]
async fn a_run_fills_in_the_variables_of_its_routine() {
    let w = World::new().await;
    let routines = format!("/api/companies/{}/routines", w.company);
    let new = json!({
        "title": "Look at {{topic}}",
        "description": "As {{tone}}",
        "assigneeAgentId": w.agent,
        "variables": [
            { "name": "tone", "type": "select", "options": ["kind", "plain"], "defaultValue": "kind" },
            { "name": "unused" },
        ],
    });
    let (status, made) = w.send("POST", &routines, STRANGER, Some(new)).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    // One for each gap, in their order.
    let names = |body: &Value| -> Vec<Value> {
        let rows = body["variables"].as_array().unwrap();
        rows.iter().map(|row| row["name"].clone()).collect()
    };
    assert_eq!(names(&made), ["topic", "tone"]);
    let one = format!("/api/routines/{}", made["id"].as_str().unwrap());
    let run = format!("{one}/run");
    let invalid = StatusCode::UNPROCESSABLE_ENTITY;

    // Nobody can be asked when a schedule fires.
    let daily = json!({ "kind": "schedule", "cronExpression": "0 9 * * *" });
    let triggers = format!("{one}/triggers");
    let post = async |path: &str, body: Value| w.send("POST", path, STRANGER, Some(body)).await;
    let (status, body) = post(&triggers, daily.clone()).await;
    assert_eq!(status, invalid, "{body}");
    let mut off = daily.clone();
    off["enabled"] = json!(false);
    let (status, body) = post(&triggers, off).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let trigger = format!("/api/routine-triggers/{}", body["id"].as_str().unwrap());
    let on = json!({ "enabled": true });
    let (status, _) = w.send("PATCH", &trigger, STRANGER, Some(on.clone())).await;
    assert_eq!(status, invalid);

    let topic = |topic: &str| json!({ "variables": { "topic": topic } });
    for (sent, why) in [
        (json!({}), "Missing routine variables: topic"),
        (topic(" "), "Missing routine variables: topic"),
        (
            json!({ "variables": { "topic": "x", "tone": "rude" } }),
            "one of: kind, plain",
        ),
        (json!({ "variables": { "topic": ["x"] } }), "variables must"),
        (json!({ "source": "webhook" }), "source must"),
        (
            json!({ "executionWorkspaceId": Uuid::now_v7() }),
            "not supported",
        ),
        (json!({ "idempotencyKey": "x".repeat(256) }), "at most 255"),
    ] {
        let (status, body) = post(&run, sent.clone()).await;
        assert_eq!(status, invalid, "{sent} {body}");
        assert!(body["error"].as_str().unwrap().contains(why), "{body}");
    }
    let count = async || -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM routine_runs")
            .fetch_one(w.store.pool())
            .await
            .unwrap()
    };
    assert_eq!(count().await, 0);

    // Filled in once: what was sent is not a template.
    let (status, first) = post(&run, topic("{{tone}}")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    assert_eq!(first["status"], "issue_created");
    let said: (String, String) =
        sqlx::query_as("SELECT title, description FROM issues WHERE id = ?")
            .bind(first["issueId"].as_str().unwrap().to_owned())
            .fetch_one(w.store.pool())
            .await
            .unwrap();
    assert_eq!(said, ("Look at {{tone}}".to_owned(), "As kind".to_owned()));
    // The same words join it, other words are other work.
    let (_, joined) = post(&run, topic("{{tone}}")).await;
    assert_eq!(joined["status"], "coalesced", "{joined}");
    assert_eq!(joined["issueId"], first["issueId"]);
    let (_, other) = post(&run, topic("Cats")).await;
    assert_eq!(other["status"], "issue_created", "{other}");
    // One run for each key.
    let mut keyed = topic("Dogs");
    keyed["idempotencyKey"] = json!("k");
    let (_, dogs) = post(&run, keyed.clone()).await;
    let before = count().await;
    let (status, again) = post(&run, keyed).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{again}");
    assert_eq!(again["id"], dogs["id"]);
    assert_eq!(count().await, before);

    // With a default it can be scheduled, and then keeps needing one.
    let defaults = json!({ "variables": [{ "name": "topic", "defaultValue": "Birds" }] });
    let (status, body) = w.send("PATCH", &one, STRANGER, Some(defaults)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = w.send("PATCH", &trigger, STRANGER, Some(on)).await;
    assert_eq!(status, invalid, "tone lost its definition: {body}");
    let plain = json!({ "description": "Plainly" });
    let (status, _) = w.send("PATCH", &one, STRANGER, Some(plain)).await;
    assert_eq!(status, StatusCode::OK);
    let on = json!({ "enabled": true });
    let (status, body) = w.send("PATCH", &trigger, STRANGER, Some(on)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let gap = json!({ "description": "For {{who}}" });
    let (status, body) = w.send("PATCH", &one, STRANGER, Some(gap)).await;
    assert_eq!(status, invalid, "{body}");
}

/// Where a run goes, whom it is given to, and who sees what was sent.
#[tokio::test]
async fn a_run_is_only_as_open_as_where_it_came_from() {
    let w = World::new().await;
    let vault = w.private_project().await;
    let other = w
        .store
        .create_agent(
            w.company,
            "Second",
            AgentRole::Engineer,
            &AdapterType::new("process").unwrap(),
            &json!({}),
            None,
            false,
        )
        .await
        .unwrap()
        .id;
    let routines = format!("/api/companies/{}/routines", w.company);
    let new = json!({ "title": "Weekly", "assigneeAgentId": w.agent });
    let (_, made) = w.send("POST", &routines, STRANGER, Some(new)).await;
    let one = format!("/api/routines/{}", made["id"].as_str().unwrap());
    let run = format!("{one}/run");
    let send = async |key: &str, body: Value| w.send("POST", &run, key, Some(body)).await;

    // Another project or agent for one run, within the caller's reach.
    for (key, body, answer) in [
        (
            STRANGER,
            json!({ "projectId": vault }),
            StatusCode::NOT_FOUND,
        ),
        (
            AGENT,
            json!({ "assigneeAgentId": other }),
            StatusCode::FORBIDDEN,
        ),
        (
            STRANGER,
            json!({ "assigneeAgentId": Uuid::now_v7() }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            STRANGER,
            json!({ "triggerId": Uuid::now_v7() }),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let (status, told) = send(key, body.clone()).await;
        assert_eq!(status, answer, "{key} {body} {told}");
    }
    let (status, given) = send(STRANGER, json!({ "assigneeAgentId": other })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{given}");
    let to: String = sqlx::query_scalar("SELECT assignee_agent_id FROM issues WHERE id = ?")
        .bind(given["issueId"].as_str().unwrap().to_owned())
        .fetch_one(w.store.pool())
        .await
        .unwrap();
    assert_eq!(to, other.to_string());

    // What was sent into a private place is not shown to others.
    let words = json!({ "projectId": vault, "payload": { "note": "Private words" } });
    let (status, hidden) = send(ADMIN, words).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{hidden}");
    let runs = format!("{one}/runs");
    for (key, shown) in [(ADMIN, true), (STRANGER, false)] {
        let (_, body) = w.send("GET", &runs, key, None).await;
        assert_eq!(body.to_string().contains("Private words"), shown, "{key}");
        let (_, short) = w.send("GET", &format!("{runs}?limit=1"), key, None).await;
        assert_eq!(short.as_array().unwrap().len(), 1);
    }
    // Nor how that goes, and a trigger does not name it.
    let hidden = hidden["issueId"].as_str().unwrap().to_owned();
    w.exec(
        "UPDATE issues SET status = 'blocked' WHERE id = ?",
        &[&hidden],
    )
    .await;
    assert_eq!(w.store.settle_routine_runs(None).await.unwrap(), 1);
    for (key, status) in [(ADMIN, "failed"), (STRANGER, "issue_created")] {
        let (_, body) = w.send("GET", &runs, key, None).await;
        assert_eq!(body[0]["status"], status, "{key} {body}");
        assert_eq!(body[0]["failureReason"].is_null(), key == STRANGER);
    }
    let hook = json!({ "kind": "webhook", "signingMode": "bearer" });
    let (status, hook) = w
        .send("POST", &format!("{one}/triggers"), ADMIN, Some(hook))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{hook}");
    let words = json!({ "projectId": vault, "triggerId": hook["id"] });
    let (status, by_hook) = send(ADMIN, words).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{by_hook}");
    let (_, seen) = w.send("GET", &one, STRANGER, None).await;
    assert_eq!(seen["triggers"][0]["lastResult"], "Created execution issue");
    assert!(
        !seen
            .to_string()
            .contains(by_hook["issueId"].as_str().unwrap())
    );

    // An agent on a private task starts private work.
    let (secret, open) = (w.private_task().await, w.task("Open", None).await);
    w.exec(
        "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
        &[&w.agent.to_string(), &secret.to_string()],
    )
    .await;
    let id = made["id"].as_str().unwrap().to_owned();
    for (task, parent, private) in [
        (secret, None, Some(true)),
        (open, None, Some(false)),
        // It cannot bring what it knows out under an open task, nor into a
        // place it cannot see.
        (secret, Some(open), None),
        (secret, Some(w.private_task().await), None),
    ] {
        let parent = parent.map_or_else(String::new, |parent| parent.to_string());
        let place = "UPDATE routines SET parent_issue_id = NULLIF(?, '') WHERE id = ?";
        w.exec(place, &[&parent, &id]).await;
        let by = w.run_on(task).await;
        let (router, token) = w.run_token(by).await;
        let request = Request::builder()
            .method("POST")
            .uri(&run)
            .header("host", "localhost")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "payload": { "note": "x" } }).to_string(),
            ))
            .unwrap();
        let answer = router.oneshot(request).await.unwrap();
        let Some(private) = private else {
            assert_eq!(answer.status(), StatusCode::UNPROCESSABLE_ENTITY);
            continue;
        };
        assert_eq!(answer.status(), StatusCode::ACCEPTED);
        let made: (String, Option<String>) = sqlx::query_as(
            "SELECT visibility, created_by_agent_id FROM issues \
             WHERE origin_kind = 'routine_execution' ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .fetch_one(w.store.pool())
        .await
        .unwrap();
        assert_eq!(made.0 == "private", private, "{made:?}");
        assert_eq!(made.1, Some(w.agent.to_string()));
    }

    // Nor into a private project with members of its own.
    let team = w.private_project().await;
    w.exec(
        "UPDATE routines SET parent_issue_id = NULL, project_id = ? WHERE id = ?",
        &[&team.to_string(), &id],
    )
    .await;
    let by = IssueCreator {
        agent_id: Some(w.agent),
        run_id: Some(w.run_on(secret).await),
        ..IssueCreator::default()
    };
    let request = |project| paperclip_db::routine_dispatch::RoutineDispatch {
        company_id: w.company,
        routine_id: id.parse().unwrap(),
        trigger_id: None,
        source: paperclip_db::routine_dispatch::RoutineSource::Manual,
        payload: None,
        variables: None,
        assignee_agent_id: None,
        project_id: project,
        scope: &paperclip_db::resource_visibility::ReadScope::System,
        idempotency_key: None,
        reject_replay: false,
        by: &by,
        from_run: by.run_id,
        note: None,
    };
    let fired = w.store.dispatch_routine(&request(None)).await;
    assert!(fired.is_err(), "{fired:?}");
    // Its own project it may.
    w.exec(
        "UPDATE issues SET project_id = ? WHERE id = ?",
        &[&team.to_string(), &secret.to_string()],
    )
    .await;
    let fired = w.store.dispatch_routine(&request(None)).await;
    assert!(fired.is_ok(), "{fired:?}");
    let fired = w.store.dispatch_routine(&request(Some(vault))).await;
    assert!(fired.is_err(), "{fired:?}");

    // A page of another site cannot send one as text.
    let request = Request::builder()
        .method("POST")
        .uri(&run)
        .header("host", "localhost")
        .header("authorization", format!("Bearer {STRANGER}"))
        .header("content-type", "text/plain")
        .body(Body::from("{}"))
        .unwrap();
    let answer = w.router.clone().oneshot(request).await.unwrap();
    assert_eq!(answer.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn tools_secrets_and_chats_follow_their_task() {
    let w = World::new().await;
    w.store
        .set_instance_experimental(&json!({ "enableResponsibilities": true }))
        .await
        .unwrap();
    let (open, secret) = (w.task("Open", None).await, w.private_task().await);
    let vault = w.private_project().await;
    let company = w.company.to_string();
    // The same rows for each task: a run, a tool call on it, the request
    // that held it back, its audit lines, a secret asked for, and an
    // outside conversation. One audit line names only the run.
    let mut rows = Vec::new();
    for issue in [open, secret] {
        let id = Uuid::now_v7();
        for sql in [
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, \
             created_at, updated_at) VALUES (?1, ?2, ?3, 'issue', ?4, 'running', ?5, ?5)",
            "INSERT INTO tool_invocations (id, company_id, agent_id, issue_id, run_id, tool_name, \
             status, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?1, 'words:' || ?4, 'succeeded', ?5, ?5)",
            "INSERT INTO tool_action_requests (id, company_id, invocation_id, issue_id, status, \
             canonical_arguments_hash, canonical_arguments_summary, requested_by_agent_id, \
             created_at, updated_at) VALUES (?1, ?2, ?1, ?4, 'approved', 'hash', '{}', ?3, ?5, ?5)",
            "INSERT INTO tool_call_events (id, company_id, event_type, agent_id, run_id, issue_id, \
             invocation_id, tool_name, outcome, created_at) \
             VALUES (?1, ?2, 'call_completed', ?3, ?1, ?4, ?1, 'words:' || ?4, 'success', ?5)",
            "INSERT INTO tool_call_events (id, company_id, event_type, agent_id, run_id, \
             tool_name, outcome, created_at) \
             VALUES (?6, ?2, 'call_failed', ?3, ?1, 'words:' || ?4, 'failure', ?5)",
            "INSERT INTO company_secret_proposals (id, company_id, kind, status, proposed_name, \
             proposed_key, justification, proposed_by_agent_id, origin_issue_id, origin_run_id, \
             expires_at, created_at, updated_at) VALUES (?1, ?2, 'secret', 'approved', 'Key ' || ?1, \
             ?1, 'Needed', ?3, ?4, ?1, ?5, ?5, ?5)",
            "INSERT OR IGNORE INTO chat_endpoints (id, company_id, connection_id, provider, \
             public_id, assigned_agent_id, status, capabilities, created_at, updated_at) \
             VALUES (?3, ?2, 'connection', 'slack', 'public', ?3, 'active', \
             '{}', ?5, ?5)",
            "INSERT INTO chat_conversations (id, company_id, endpoint_id, issue_id, \
             external_conversation_id, external_label, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?1, 'Room', ?5, ?5)",
        ] {
            let mut query = sqlx::query(sql)
                .bind(id.to_string())
                .bind(&company)
                .bind(w.agent.to_string())
                .bind(issue.to_string())
                .bind(STAMP);
            if sql.contains("?6") {
                query = query.bind(Uuid::now_v7().to_string());
            }
            query.execute(w.store.pool()).await.unwrap();
        }
        rows.push(id);
    }
    // Having asked for a call does not open it once its task is hidden.
    w.exec(
        "UPDATE tool_action_requests SET requested_by_user_id = \
         (SELECT id FROM \"user\" WHERE email = ?)",
        &[&format!("{STRANGER}@example.test")],
    )
    .await;
    let (shown, hidden) = (rows[0], rows[1]);
    let nowhere = Uuid::now_v7();
    let lists = [
        format!("/api/tool-gateway/audit?companyId={company}"),
        format!("/api/companies/{company}/tools/action-requests?status=approved"),
        format!("/api/companies/{company}/secret-proposals"),
        format!("/api/chat-endpoints/{}/conversations", w.agent),
    ];
    for (key, reads) in [(OWNER, true), (ADMIN, true), (STRANGER, false)] {
        for path in &lists {
            let (status, body) = w.send("GET", path, key, None).await;
            assert_eq!(status, StatusCode::OK, "{key} {path} {body}");
            let text = body.to_string();
            assert!(text.contains(&open.to_string()), "{key} {path} {text}");
            let named = text.contains(&secret.to_string()) || text.contains("\"Secret\"");
            assert_eq!(named, reads, "{key} {path} {text}");
        }
    }
    // What is hidden answers like what is not there.
    let words = json!({ "body": "Hello there", "idempotencyKey": "0123456789abcdef" });
    let call = json!({ "companyId": company });
    for (method, path, body) in [
        (
            "GET",
            format!("/api/companies/{company}/tools/runs/ID/decisions"),
            None,
        ),
        (
            "POST",
            "/api/tool-gateway/action-requests/ID/decline".to_owned(),
            Some(call.clone()),
        ),
        (
            "POST",
            "/api/tool-gateway/action-requests/ID/approve".to_owned(),
            Some(call),
        ),
        (
            "POST",
            format!(
                "/api/chat-endpoints/{}/conversations/ID/publications",
                w.agent
            ),
            Some(words),
        ),
    ] {
        let send = async |id: Uuid| {
            w.send(
                method,
                &path.replace("ID", &id.to_string()),
                STRANGER,
                body.clone(),
            )
            .await
        };
        let missing = send(nowhere).await;
        assert_eq!(send(hidden).await, missing, "{path}");
        assert_eq!(missing.0, StatusCode::NOT_FOUND, "{path}");
        assert_ne!(send(shown).await, missing, "{path}");
    }

    // Links, tool rules, tests and memberships name no hidden work either.
    let mine = format!("/api/companies/{company}/responsibilities");
    let (status, made) = w
        .send("POST", &mine, STRANGER, Some(json!({ "title": "Mine" })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let id = made["id"].as_str().unwrap();
    let links = format!("/api/responsibilities/{id}/links");
    let lookup = format!("/api/companies/{company}/responsibility-links/lookup");
    let test = format!("/api/companies/{company}/tools/policy/test");
    let member = format!("/api/companies/{company}/resource-memberships/me/projects");
    for (field, target) in [("issueId", secret), ("projectId", vault)] {
        for (method, path, body) in [
            ("POST", links.clone(), Some(json!({ field: "ID" }))),
            ("GET", format!("{lookup}?{field}=ID"), None),
            (
                "POST",
                test.clone(),
                Some(json!({
                    "companyId": company,
                    "actor": { "actorType": "user", "actorId": "someone" },
                    "runContext": { field: "ID" },
                    "request": { "toolName": "any" },
                })),
            ),
            (
                "PUT",
                format!("{member}/ID"),
                Some(json!({ "starred": true })),
            ),
        ] {
            let send = async |id: Uuid| {
                let id = id.to_string();
                let body = body.as_ref().map(|body: &Value| {
                    serde_json::from_str(&body.to_string().replace("ID\"", &format!("{id}\"")))
                        .unwrap()
                });
                w.send(method, &path.replace("ID", &id), STRANGER, body)
                    .await
            };
            assert_eq!(send(target).await, send(nowhere).await, "{method} {path}");
        }
    }
    // A link made while the task was open goes with it.
    for issue in [open, secret] {
        w.store
            .link_responsibility(w.company, id.parse().unwrap(), "issue", issue)
            .await
            .unwrap();
    }
    let (_, body) = w
        .send(
            "GET",
            &format!("/api/responsibilities/{id}"),
            STRANGER,
            None,
        )
        .await;
    assert_eq!(body["links"].as_array().unwrap().len(), 1, "{body}");
    assert_eq!(body["links"][0]["issueId"], json!(open));
}

#[tokio::test]
async fn what_happened_on_a_hidden_task_is_not_told_elsewhere() {
    let w = World::new().await;
    let company = w.company.to_string();
    let (open, secret) = (w.task("Open", None).await, w.private_task().await);
    let run = w.run_on(secret).await;
    let (question, approval, decision) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    w.exec(
        "INSERT INTO issue_thread_interactions (id, company_id, issue_id, kind, payload, \
         created_at, updated_at) VALUES (?1, ?2, ?3, 'ask_user_questions', '{}', ?4, ?4)",
        &[&question.to_string(), &company, &secret.to_string(), STAMP],
    )
    .await;
    w.exec(
        "INSERT INTO approvals (id, company_id, type, status, payload, created_at, updated_at) \
         VALUES (?1, ?2, 'request_board_approval', 'pending', ?3, ?4, ?4)",
        &[
            &approval.to_string(),
            &company,
            &json!({ "issueId": secret }).to_string(),
            STAMP,
        ],
    )
    .await;
    // It would cancel the open task, and with it the secret one below.
    let snapshots = json!({ open.to_string(): { "descendantIds": [secret] } }).to_string();
    w.exec(
        "INSERT INTO decisions (id, company_id, origin_agent_id, origin_issue_id, \
         origin_run_id, rule_key, title, body, options_json, expires_at, signed_spec, \
         target_snapshots_json, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, 'secret-rule', 'Choose', 'Why', '[]', \
         '2999-01-01T00:00:00.000Z', 'x', ?6, ?7, ?7)",
        &[
            &decision.to_string(),
            &company,
            &w.agent.to_string(),
            &open.to_string(),
            &run.to_string(),
            &snapshots,
            STAMP,
        ],
    )
    .await;
    for (kind, id) in [
        ("issue", open),
        ("issue_thread_interaction", question),
        ("approval", approval),
        ("decision", decision),
        ("heartbeat_run", run),
    ] {
        w.store
            .log_activity(
                w.company,
                "agent",
                &w.agent.to_string(),
                "test.happened",
                kind,
                &id.to_string(),
                Some(w.agent),
                Some(run),
                &json!({}),
            )
            .await
            .unwrap();
    }
    // The run is a bar on the open task's line only for who may read it.
    w.exec(
        "UPDATE heartbeat_runs SET created_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') \
         WHERE id = ?",
        &[&run.to_string()],
    )
    .await;
    let line = format!("/api/companies/{company}/timeline?issueId={open}");
    for (key, readable) in [(ADMIN, true), (STRANGER, false)] {
        let (status, body) = w.send("GET", &line, key, None).await;
        assert_eq!(status, StatusCode::OK, "{key} {body}");
        let named = body.to_string().contains(&run.to_string());
        assert_eq!(named, readable, "{key} {body}");
    }
    let activity = format!("/api/companies/{company}/activity");
    let runs = format!("/api/issues/{open}/runs");
    let task_activity = format!("/api/issues/{open}/activity");
    let stats = format!("/api/companies/{company}/decisions/stats?groupBy=ruleKey");
    for (key, readable) in [(OWNER, true), (ADMIN, true), (STRANGER, false)] {
        let (status, entries) = w.send("GET", &activity, key, None).await;
        assert_eq!(status, StatusCode::OK, "{key} {entries}");
        let mut entries = entries.as_array().unwrap().clone();
        entries.retain(|entry| entry["action"] == "test.happened");
        assert_eq!(entries.len(), if readable { 5 } else { 1 }, "{key}");
        let about_open = entries
            .iter()
            .find(|entry| entry["entityId"] == json!(open))
            .unwrap();
        let shown = if readable { json!(run) } else { Value::Null };
        assert_eq!(about_open["runId"], shown, "{key}");

        // The run came by on the open task; its error is the secret one's.
        for path in [&runs, &task_activity] {
            let (status, rows) = w.send("GET", path, key, None).await;
            assert_eq!(status, StatusCode::OK, "{key} {path} {rows}");
            let text = rows.to_string();
            assert_eq!(text.contains(&run.to_string()), readable, "{key} {text}");
        }
        let read = format!("/api/decisions/{decision}");
        let (status, body) = w.send("GET", &read, key, None).await;
        let expected = if readable {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        };
        assert_eq!(status, expected, "{key} {body}");
        let (status, body) = w.send("GET", &stats, key, None).await;
        assert_eq!(status, StatusCode::OK, "{key} {body}");
        assert_eq!(body["totals"]["proposed"], json!(i64::from(readable)));
        let named = body.to_string().contains("secret-rule");
        assert_eq!(named, readable, "{key} {body}");
    }
    // A reader who sees none of it still moves past it.
    let scope = paperclip_db::resource_visibility::ReadScope::User(Uuid::now_v7().to_string());
    let (rows, last) = w
        .store
        .list_activity_since(w.company, &scope, None, 100)
        .await
        .unwrap();
    let hidden = [question, approval, decision, run].map(|id| json!(id));
    assert!(rows.iter().all(|row| !hidden.contains(&row["entityId"])));
    let newest = w.store.newest_activity_key(w.company).await.unwrap();
    assert!(newest.is_some());
    assert_eq!(last, newest);

    // The server's own wakeup keys are no way to that run.
    let wakeup = format!("/api/agents/{}/wakeup", w.agent);
    let known = format!("interaction:{question}:accepted");
    w.exec(
        "INSERT INTO agent_wakeup_requests (id, company_id, agent_id, source, status, \
         idempotency_key, run_id, requested_at, created_at, updated_at) \
         VALUES (?1, ?2, ?3, 'automation', 'finished', ?4, ?5, ?6, ?6, ?6)",
        &[
            &Uuid::now_v7().to_string(),
            &company,
            &w.agent.to_string(),
            &known,
            &run.to_string(),
            STAMP,
        ],
    )
    .await;
    let body = json!({ "idempotencyKey": known });
    let mut own = Vec::new();
    for _ in 0..2 {
        let (status, woken) = w.send("POST", &wakeup, AGENT, Some(body.clone())).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{woken}");
        assert_ne!(woken["id"], json!(run), "{woken}");
        own.push(woken["id"].clone());
    }
    assert_eq!(own[0], own[1], "a caller's own key still replays");
    for key in [AGENT, STRANGER] {
        let wake = async |issue: Uuid| {
            let body = json!({ "issueId": issue });
            w.send("POST", &wakeup, key, Some(body)).await
        };
        let hidden = wake(secret).await;
        assert_eq!(hidden.0, StatusCode::NOT_FOUND, "{key} {}", hidden.1);
        assert_eq!(hidden, wake(Uuid::now_v7()).await, "{key}");
    }

    // Asking for approval about a hidden task answers as about none.
    let approvals = format!("/api/companies/{company}/approvals");
    let ask = async |key: &'static str, field: &str, id: String| {
        let body = json!({ "type": "request_board_approval", "payload": { field: id } });
        w.send("POST", &approvals, key, Some(body)).await
    };
    for field in ["issueId", "sourceIssueId"] {
        let hidden = ask(STRANGER, field, secret.to_string()).await;
        let missing = ask(STRANGER, field, Uuid::now_v7().to_string()).await;
        assert_eq!(hidden, missing, "{field}");
        assert_eq!(hidden.0, StatusCode::UNPROCESSABLE_ENTITY, "{field}");
        // Any spelling of the ID is stored as the one the rule compares.
        let (status, made) = ask(OWNER, field, secret.simple().to_string()).await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
        assert_eq!(made["payload"][field], json!(secret), "{made}");
        let path = format!("/api/approvals/{}", made["id"].as_str().unwrap());
        for (key, status) in [(OWNER, StatusCode::OK), (STRANGER, StatusCode::NOT_FOUND)] {
            assert_eq!(w.send("GET", &path, key, None).await.0, status, "{key}");
        }
    }

    // Spending keeps its amount and loses what it was for.
    w.exec(
        "INSERT INTO finance_events (id, company_id, issue_id, heartbeat_run_id, description, \
         event_kind, biller, amount_sub_cents, occurred_at, created_at) \
         VALUES ('spent', ?1, ?2, ?3, 'Secret words', 'charge', 'someone', 100, ?4, ?4)",
        &[&company, &secret.to_string(), &run.to_string(), STAMP],
    )
    .await;
    let spent =
        format!("/api/companies/{company}/finance-events?from={STAMP}&to=2026-01-02T00:00:00.000Z");
    for (key, readable) in [(OWNER, true), (STRANGER, false)] {
        let (status, rows) = w.send("GET", &spent, key, None).await;
        assert_eq!(status, StatusCode::OK, "{key} {rows}");
        assert_eq!(rows[0]["amountSubCents"], 100, "{key} {rows}");
        for field in ["issueId", "heartbeatRunId", "description"] {
            assert_eq!(rows[0][field].is_string(), readable, "{key} {field} {rows}");
        }
    }
}

#[tokio::test]
async fn a_case_keeps_every_source_it_was_written_from() {
    let w = World::new().await;
    w.store
        .set_instance_experimental(&json!({ "enableCases": true }))
        .await
        .unwrap();
    let company = w.company.to_string();
    let secret = w.private_task().await;
    let vault = w.private_project().await;
    let cases = format!("/api/companies/{company}/cases");
    let case = |kind: &str, title: &str| json!({ "caseType": kind, "title": title, "key": title });
    let make = async |key: &'static str, body: Value| -> String {
        let (status, body) = w.send("POST", &cases, key, Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{key} {body}");
        body["id"].as_str().unwrap().to_owned()
    };
    // Four open cases, which an agent working on the secret task then
    // changes, comments on by document, links, and updates by key.
    let mut touched = Vec::new();
    for title in ["Patched", "Documented", "Linked", "Keyed"] {
        touched.push(make(OWNER, case("open-type", title)).await);
    }
    let run = w.run_on(secret).await;
    let (router, token) = w.run_token(run).await;
    let other = w.task("Open", None).await;
    let by_run = World {
        router,
        store: w.store.clone(),
        ..w
    };
    let requests = [
        (
            "PATCH",
            format!("/api/cases/{}", touched[0]),
            json!({ "summary": "Secret words" }),
        ),
        (
            "PUT",
            format!("/api/cases/{}/documents/notes", touched[1]),
            json!({ "format": "markdown", "body": "Secret words" }),
        ),
        (
            "POST",
            format!("/api/cases/{}/links", touched[2]),
            json!({ "issueId": other, "role": "reference" }),
        ),
        ("POST", cases.clone(), case("open-type", "Keyed")),
        ("POST", cases.clone(), case("secret-type", "Created")),
    ];
    for id in &touched {
        let path = format!("/api/cases/{id}");
        let (status, body) = by_run.send("GET", &path, STRANGER, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    for (method, path, body) in requests {
        let (status, body) = by_run.send(method, &path, &token, Some(body)).await;
        assert!(status.is_success(), "{method} {path} {status} {body}");
        if status == StatusCode::CREATED && body["caseType"] == "secret-type" {
            touched.push(body["id"].as_str().unwrap().to_owned());
        }
    }
    let w = by_run;
    assert_eq!(touched.len(), 5);
    for id in &touched {
        for (key, status) in [(OWNER, StatusCode::OK), (STRANGER, StatusCode::NOT_FOUND)] {
            let (answer, body) = w.send("GET", &format!("/api/cases/{id}"), key, None).await;
            assert_eq!(answer, status, "{key} {body}");
        }
    }
    let types = format!("{cases}/types");
    for (key, expected) in [
        (OWNER, json!(["open-type", "secret-type"])),
        (STRANGER, json!([])),
    ] {
        assert_eq!(w.send("GET", &types, key, None).await.1, expected, "{key}");
    }

    // A case in a private project before moves were recorded.
    let mut body = case("bug", "Older");
    body["projectId"] = json!(vault);
    let (_, older) = w.send("POST", &cases, ADMIN, Some(body)).await;
    let older = older["id"].as_str().unwrap();
    w.exec(
        "DELETE FROM case_access_sources WHERE case_id = ?",
        &[older],
    )
    .await;
    let path = format!("/api/cases/{older}");
    let body = Some(json!({ "projectId": null }));
    let (status, body) = w.send("PATCH", &path, ADMIN, body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = w.send("GET", &path, STRANGER, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A readable case under a hidden one, which also mentions the task.
    let (_, child) = w
        .send("POST", &cases, OWNER, Some(case("bug", "Child")))
        .await;
    let child = child["id"].as_str().unwrap();
    let path = format!("/api/cases/{child}");
    let body = Some(json!({ "parentCaseId": touched[0] }));
    let (status, body) = w.send("PATCH", &path, OWNER, body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let link = Some(json!({ "issueId": secret, "role": "reference" }));
    let (status, body) = w.send("POST", &format!("{path}/links"), OWNER, link).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    for (key, readable) in [(OWNER, true), (STRANGER, false)] {
        for (path, ids) in [
            (
                format!("{path}/events"),
                vec![&touched[0], &secret.to_string()],
            ),
            (cases.clone(), vec![&touched[0]]),
        ] {
            let (status, body) = w.send("GET", &path, key, None).await;
            assert_eq!(status, StatusCode::OK, "{key} {body}");
            for id in ids {
                let named = body.to_string().contains(id.as_str());
                assert_eq!(named, readable, "{key} {path} {body}");
            }
        }
    }
    // Asking by a parent one may not read finds nothing.
    let by_parent = format!("/api/companies/{}/cases?parent={}", w.company, touched[0]);
    for (key, found) in [(OWNER, true), (STRANGER, false)] {
        let (status, body) = w.send("GET", &by_parent, key, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(!body.as_array().unwrap().is_empty(), found, "{key} {body}");
    }
    // Sending back the parent it was shown, none, changes nothing.
    let body = Some(json!({ "title": "Renamed", "parentCaseId": null }));
    let (status, body) = w.send("PATCH", &path, STRANGER, body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, body) = w.send("GET", &path, OWNER, None).await;
    assert_eq!(body["title"], "Renamed");
    assert_eq!(body["parentCaseId"], json!(touched[0]), "{body}");
}

#[tokio::test]
async fn tools_and_skills_do_not_carry_hidden_work_along() {
    let w = World::new().await;
    let company = w.company.to_string();
    let (open, secret) = (w.task("Open", None).await, w.private_task().await);
    let vault = w.private_project().await;
    let nowhere = Uuid::now_v7();

    // A call for the secret task, made on a run that has no task.
    let run = Uuid::now_v7().to_string();
    w.exec(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, status, created_at, updated_at) \
         VALUES (?1, ?2, ?3, 'running', ?4, ?4)",
        &[&run, &company, &w.agent.to_string(), STAMP],
    )
    .await;
    w.exec(
        "INSERT INTO tool_invocations (id, company_id, agent_id, issue_id, run_id, tool_name, \
         status, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?1, 'send', 'succeeded', ?5, ?5)",
        &[
            &run,
            &company,
            &w.agent.to_string(),
            &secret.to_string(),
            STAMP,
        ],
    )
    .await;
    let path = format!("/api/companies/{company}/tools/runs/{run}/decisions");
    for (key, calls) in [(OWNER, 1), (STRANGER, 0)] {
        let (status, body) = w.send("GET", &path, key, None).await;
        assert_eq!(status, StatusCode::OK, "{key} {body}");
        assert_eq!(body["decisions"].as_array().unwrap().len(), calls, "{key}");
    }

    // The folder of a private project is as far away as any other.
    let base = std::env::temp_dir().join(format!("privacy-skill-{}", Uuid::now_v7()));
    let (inside, outside) = (base.join("vault"), base.join("elsewhere"));
    for dir in [&inside, &outside] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("NOTES.md"), "# Private words\n").unwrap();
        std::fs::write(dir.join("settings.env"), "WORDS=private\n").unwrap();
    }
    // An open project whose folder holds another one of the private one's.
    let shared = w.store.create_project(w.company, None, "Shared", None);
    let shared = shared.await.unwrap().id;
    let (around, nested) = (base.join("shared"), base.join("shared/nested"));
    let kit = inside.join("kit");
    for dir in [&around.join("tool"), &nested, &kit] {
        std::fs::create_dir_all(dir).unwrap();
        let name = dir.file_name().unwrap().to_string_lossy();
        let text = format!("---\nname: {name}\n---\n# {name}\n");
        std::fs::write(dir.join("SKILL.md"), text).unwrap();
    }
    std::fs::write(kit.join("plans.md"), "# Plans\n").unwrap();
    for (project, name, cwd) in [
        (vault, "Main", &inside),
        (vault, "Nested", &nested),
        (shared, "Main", &around),
    ] {
        w.exec(
            "INSERT INTO project_workspaces (id, company_id, project_id, name, cwd, created_at, \
             updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            &[
                &Uuid::now_v7().to_string(),
                &company,
                &project.to_string(),
                name,
                &cwd.to_string_lossy(),
                STAMP,
            ],
        )
        .await;
    }
    let import = format!("/api/companies/{company}/skills/import");
    let source = async |key: &'static str, file: std::path::PathBuf| {
        let body = json!({ "source": file.to_string_lossy() });
        w.send("POST", &import, key, Some(body)).await
    };
    let hidden = source(STRANGER, inside.join("NOTES.md")).await;
    assert_eq!(hidden.0, StatusCode::FORBIDDEN, "{}", hidden.1);
    assert_eq!(hidden, source(STRANGER, outside.join("NOTES.md")).await);
    // Its readers import Markdown from it, and nothing else.
    let (status, body) = source(ADMIN, inside.join("settings.env")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = source(ADMIN, inside.join("NOTES.md")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    // Skills in the private folder are passed over, not imported along.
    let (status, body) = source(STRANGER, around.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let slugs = body["imported"].as_array().unwrap().iter();
    let slugs: Vec<_> = slugs.map(|skill| &skill["slug"]).collect();
    assert_eq!(slugs, ["tool"], "{body}");
    // Looked through, the folder does not name the private one in it.
    let main: String = sqlx::query_scalar(
        "SELECT id FROM project_workspaces WHERE project_id = ? AND name = 'Main'",
    )
    .bind(shared.to_string())
    .fetch_one(w.store.pool())
    .await
    .unwrap();
    let browse = format!("/api/companies/{company}/skills/browse-project");
    for (key, named, into) in [
        (ADMIN, &["nested", "tool"][..], StatusCode::OK),
        (STRANGER, &["tool"][..], StatusCode::NOT_FOUND),
    ] {
        let mut body = json!({ "projectId": shared, "workspaceId": main });
        let (status, told) = w.send("POST", &browse, key, Some(body.clone())).await;
        assert_eq!(status, StatusCode::OK, "{key} {told}");
        let entries = told["entries"].as_array().unwrap().iter();
        let names: Vec<_> = entries.map(|entry| &entry["name"]).collect();
        assert_eq!(names, named, "{key}");
        body["path"] = json!("nested");
        let (status, told) = w.send("POST", &browse, key, Some(body)).await;
        assert_eq!(status, into, "{key} {told}");
    }
    // An audit names the files of the folder only to its readers.
    let (status, body) = source(ADMIN, kit.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let imported = body["imported"][0]["id"].as_str().unwrap().to_owned();
    let audit = format!("/api/companies/{company}/skills/{imported}/audit");
    for (key, named) in [(ADMIN, true), (STRANGER, false)] {
        let (status, body) = w.send("POST", &audit, key, None).await;
        assert_eq!(status, StatusCode::OK, "{key} {body}");
        assert_eq!(body.to_string().contains("plans.md"), named, "{key} {body}");
    }
    std::fs::remove_dir_all(&base).unwrap();

    // A skill scanned from it is the company's; where it came from is not.
    let folder = w
        .store
        .ensure_project_skill_folder(w.company, vault, "Vault words")
        .await
        .unwrap()
        .id;
    let from = json!({
        "sourceKind": "project_scan",
        "projectId": vault,
        "projectName": "Vault words",
        "workspaceCwd": "/srv/vault-words",
    });
    let skill = w
        .store
        .import_legacy_company_skill(
            w.company,
            "local/scanned",
            "scanned",
            "Scanned",
            None,
            "local_path",
            Some("/srv/vault-words/skills/scanned"),
            Some(&from.to_string()),
            "# Scanned",
            None,
        )
        .await
        .unwrap();
    let skill = skill["id"].as_str().unwrap();
    w.exec(
        "UPDATE company_skills SET folder_id = ? WHERE id = ?",
        &[&folder.to_string(), skill],
    )
    .await;
    let skills = format!("/api/companies/{company}/skills");
    let folders = format!("/api/companies/{company}/folders");
    for (key, readable) in [(ADMIN, true), (STRANGER, false), (AGENT, false)] {
        for path in [
            skills.clone(),
            format!("{skills}/{skill}"),
            format!("{skills}/{skill}/fork-precheck"),
            format!("{skills}/{imported}"),
            format!("{skills}/{imported}/fork-precheck"),
            format!("{folders}?kind=skill"),
        ] {
            let (status, body) = w.send("GET", &path, key, None).await;
            assert_eq!(status, StatusCode::OK, "{key} {path} {body}");
            let text = body.to_string().to_lowercase();
            let (main, inner) = (inside.to_string_lossy(), nested.to_string_lossy());
            let vault = vault.to_string();
            for word in ["vault words", "vault-words", &main, &inner, &vault] {
                assert!(readable || !text.contains(word), "{key} {path} {text}");
            }
            assert!(!readable || text.contains("vault"), "{key} {path} {text}");
        }
    }
    let create = async |folder: Uuid| {
        let body = json!({ "name": "Mine", "markdown": "# Mine", "folderId": folder });
        w.send("POST", &skills, STRANGER, Some(body)).await
    };
    let hidden = create(folder).await;
    assert_eq!(hidden.0, StatusCode::NOT_FOUND, "{}", hidden.1);
    assert_eq!(hidden, create(nowhere).await);
    for (method, body) in [("PATCH", Some(json!({ "name": "Mine" }))), ("DELETE", None)] {
        let hidden = format!("{folders}/{folder}");
        let hidden = w.send(method, &hidden, STRANGER, body.clone()).await;
        let missing = format!("{folders}/{nowhere}");
        assert_eq!(hidden, w.send(method, &missing, STRANGER, body).await);
        assert_eq!(hidden.0, StatusCode::NOT_FOUND, "{method}");
    }

    // Managing tools, as every member may, does not open the work they
    // are bound to.
    let gateway = Uuid::now_v7().to_string();
    w.exec(
        "INSERT INTO tool_profiles (id, company_id, profile_key, name, created_at, updated_at) \
         VALUES (?1, ?2, 'profile', 'Profile', ?3, ?3)",
        &[&gateway, &company, STAMP],
    )
    .await;
    w.exec(
        "INSERT INTO tool_mcp_gateways (id, company_id, name, slug, profile_id, issue_id, \
         created_at, updated_at) VALUES (?1, ?2, 'Gateway', 'gateway', ?1, ?3, ?4, ?4)",
        &[&gateway, &company, &secret.to_string(), STAMP],
    )
    .await;
    let gateways = format!("/api/companies/{company}/tools/gateways");
    let (status, _) = w.send("GET", &gateways, VIEWER, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = w.send("GET", &gateways, STRANGER, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let one = format!("/api/tool-gateway/gateways/{gateway}");
    for (method, path, body, expected) in [
        (
            "POST",
            format!("{one}/tokens"),
            json!({ "companyId": company, "name": "Mine", "clientLabel": "Mine" }),
            StatusCode::FORBIDDEN,
        ),
        (
            "PATCH",
            one.clone(),
            json!({ "companyId": company, "name": "Mine" }),
            StatusCode::FORBIDDEN,
        ),
        (
            "PATCH",
            one.clone(),
            json!({ "companyId": company, "status": "disabled" }),
            StatusCode::OK,
        ),
    ] {
        let (status, answer) = w.send(method, &path, STRANGER, Some(body)).await;
        assert_eq!(status, expected, "{method} {path} {answer}");
    }
    let policies = format!("/api/companies/{company}/tools/policies");
    for (field, target) in [("issueIds", secret), ("projectIds", vault)] {
        let point = async |id: Uuid| {
            let body = json!({
                "name": "Policy", "policyType": "block", "selectors": { field: [id] },
            });
            w.send("POST", &policies, STRANGER, Some(body)).await
        };
        let hidden = point(target).await;
        assert_eq!(hidden.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", hidden.1);
        let error = "A tool policy can only name tasks and projects you can open";
        assert_eq!(hidden.1["error"], error);
        assert_eq!(hidden, point(nowhere).await, "{field}");
    }

    // Saving what was shown keeps the project that was not.
    let product = Uuid::now_v7().to_string();
    w.exec(
        "INSERT INTO issue_work_products (id, company_id, project_id, issue_id, type, provider, \
         title, status, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, 'document', 'custom', 'Report', 'active', ?5, ?5)",
        &[
            &product,
            &company,
            &vault.to_string(),
            &open.to_string(),
            STAMP,
        ],
    )
    .await;
    let path = format!("/api/work-products/{product}");
    let body = json!({ "title": "Renamed", "projectId": null });
    let (status, body) = w.send("PATCH", &path, STRANGER, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["title"], "Renamed", "{body}");
    assert_eq!(body["projectId"], Value::Null, "{body}");
    let kept: Option<String> =
        sqlx::query_scalar("SELECT project_id FROM issue_work_products WHERE id = ?")
            .bind(&product)
            .fetch_one(w.store.pool())
            .await
            .unwrap();
    assert_eq!(kept, Some(vault.to_string()));
}

/// An administrator reads the task, but an agent does not work on it for
/// them (D82).
#[tokio::test]
async fn an_agent_is_woken_on_private_work_only_by_who_takes_part_in_it() {
    let w = World::new().await;
    let secret = w.private_task().await;
    w.exec(
        "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
        &[&w.agent.to_string(), &secret.to_string()],
    )
    .await;
    let wakeup = format!("/api/agents/{}/wakeup", w.agent);
    for (key, expected) in [
        (STRANGER, StatusCode::NOT_FOUND),
        (ADMIN, StatusCode::FORBIDDEN),
        (OWNER, StatusCode::ACCEPTED),
    ] {
        let body = Some(json!({ "issueId": secret }));
        let (status, body) = w.send("POST", &wakeup, key, body).await;
        assert_eq!(status, expected, "{key} {body}");
    }
    // A comment is no way around it.
    let comments = format!("/api/issues/{secret}/comments");
    let body = Some(json!({ "body": "Please also look at this." }));
    let (status, comment) = w.send("POST", &comments, ADMIN, body).await;
    assert_eq!(status, StatusCode::CREATED, "{comment}");
    let body = Some(json!({ "issueId": secret, "commentId": comment["id"] }));
    let (status, body) = w.send("POST", &wakeup, ADMIN, body).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

impl World {
    async fn member(&self, key: &str) -> String {
        sqlx::query_scalar("SELECT id FROM \"user\" WHERE email = ?")
            .bind(format!("{key}@example.test"))
            .fetch_one(self.store.pool())
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn a_private_task_is_shared_and_taken_back() {
    let w = World::new().await;
    let stranger = w.member(STRANGER).await;
    let issues = format!("/api/companies/{}/issues", w.company);
    let body = json!({ "title": "Mine alone", "visibility": "private" });
    let (status, made) = w.send("POST", &issues, OWNER, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(made["visibility"], "private");
    let one = format!("/api/issues/{}", made["id"].as_str().unwrap());
    let grants = format!("{one}/access-grants");
    let get = async |path: &str, key: &'static str| w.send("GET", path, key, None).await;
    assert_eq!(get(&one, OWNER).await.0, StatusCode::OK);
    assert_eq!(get(&one, STRANGER).await.0, StatusCode::NOT_FOUND);
    assert_eq!(get(&grants, STRANGER).await.0, StatusCode::NOT_FOUND);
    let body = json!({ "title": "Below", "parentId": made["id"] });
    let (_, child) = w.send("POST", &issues, OWNER, Some(body)).await;
    let child = format!("/api/issues/{}", child["id"].as_str().unwrap());

    // Sharing the child shares nothing above it.
    let subject = json!({ "subjectType": "user", "subjectId": stranger });
    let share = async |path: &str, key: &'static str, body: &Value| {
        let path = format!("{path}/access-grants");
        w.send("POST", &path, key, Some(body.clone())).await
    };
    let (status, grant) = share(&child, OWNER, &subject).await;
    assert_eq!(status, StatusCode::CREATED, "{grant}");
    assert_eq!(grant["source"], "explicit");
    assert_eq!(grant["subjectDisplayName"], STRANGER);
    let (status, again) = share(&child, OWNER, &subject).await;
    assert_eq!((status, &again["id"]), (StatusCode::OK, &grant["id"]));
    assert_eq!(get(&child, STRANGER).await.0, StatusCode::OK);
    assert_eq!(get(&one, STRANGER).await.0, StatusCode::NOT_FOUND);
    // Reading is not managing.
    for path in [
        format!("{child}/access-grants"),
        format!("{child}/privacy-constraints"),
    ] {
        assert_eq!(get(&path, STRANGER).await.0, StatusCode::FORBIDDEN);
        assert_eq!(get(&path, AGENT).await.0, StatusCode::NOT_FOUND);
    }
    assert_eq!(
        share(&child, STRANGER, &subject).await.0,
        StatusCode::FORBIDDEN
    );
    let open = json!({ "visibility": "open" });
    let (status, _) = w.send("PATCH", &child, STRANGER, Some(open.clone())).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let nobody = json!({ "subjectType": "user", "subjectId": Uuid::now_v7() });
    for (body, expected) in [
        (nobody, StatusCode::UNPROCESSABLE_ENTITY),
        (
            json!({ "subjectType": "team", "subjectId": stranger }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        assert_eq!(share(&child, OWNER, &body).await.0, expected);
    }

    // Who gets in, and why.
    let (status, access) = get(&format!("{child}/access-grants"), OWNER).await;
    assert_eq!(status, StatusCode::OK, "{access}");
    let sources = access.as_array().unwrap().iter();
    let mut sources: Vec<_> = sources
        .map(|entry| {
            (
                entry["source"].as_str().unwrap(),
                entry["inherited"] == true,
            )
        })
        .collect();
    sources.dedup();
    assert_eq!(
        sources,
        [
            ("explicit", false),
            ("project", true),
            ("owner", false),
            ("owner", true)
        ],
        "{access}"
    );
    let (_, held) = get(&format!("{child}/privacy-constraints"), OWNER).await;
    assert_eq!(held["publicBlockedBy"], "parent");
    assert_eq!(held["leavesPersonalProject"], false);
    let (_, held) = get(&format!("{one}/privacy-constraints"), OWNER).await;
    assert_eq!(held["publicBlockedBy"], Value::Null);
    assert_eq!(held["leavesPersonalProject"], true);

    // Another task's path does not reach the grant; its own does, once.
    assert_eq!(grant["agentVisibility"], Value::Null);
    let grant = grant["id"].as_str().unwrap();
    for (path, expected) in [
        (&one, StatusCode::NOT_FOUND),
        (&child, StatusCode::OK),
        (&child, StatusCode::NOT_FOUND),
    ] {
        let path = format!("{path}/access-grants/{grant}/revoke");
        let (status, body) = w.send("POST", &path, OWNER, None).await;
        assert_eq!(status, expected, "{path} {body}");
    }
    assert_eq!(get(&child, STRANGER).await.0, StatusCode::NOT_FOUND);
    // The feed tells its readers only.
    let feed = format!("/api/companies/{}/activity", w.company);
    for (key, told) in [(OWNER, true), (STRANGER, false)] {
        let (status, body) = get(&feed, key).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let body = body.to_string();
        assert_eq!(body.contains("issue_access_grant.created"), told, "{key}");
    }

    // Opened again, it needs no grants.
    let (status, body) = w.send("PATCH", &child, OWNER, Some(open.clone())).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = w.send("PATCH", &one, OWNER, Some(open)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["visibility"], "open");
    assert_eq!(get(&one, STRANGER).await.0, StatusCode::OK);
    assert_eq!(get(&child, STRANGER).await.0, StatusCode::NOT_FOUND);
    assert_eq!(share(&one, OWNER, &subject).await.0, StatusCode::CONFLICT);
}

#[tokio::test]
async fn an_agent_may_close_its_task_and_not_open_it() {
    let w = World::new().await;
    let task = w.task("Open", None).await;
    let path = format!("/api/issues/{task}");
    w.exec(
        "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
        &[&w.agent.to_string(), &task.to_string()],
    )
    .await;
    for (visibility, expected) in [
        ("private", StatusCode::OK),
        ("open", StatusCode::FORBIDDEN),
        ("secret", StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let body = Some(json!({ "visibility": visibility }));
        let (status, body) = w.send("PATCH", &path, AGENT, body).await;
        assert_eq!(status, expected, "{visibility} {body}");
    }
    let (status, _) = w.send("GET", &path, STRANGER, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Someone who does not manage the task cannot close it either.
    let other = format!("/api/issues/{}", w.task("Another", None).await);
    let body = Some(json!({ "visibility": "private" }));
    let (status, _) = w.send("PATCH", &other, STRANGER, body).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// A child's manager who may not open the task above sees that access
/// is inherited, not from where.
#[tokio::test]
async fn an_access_list_does_not_name_a_hidden_parent() {
    let w = World::new().await;
    let stranger = w.member(STRANGER).await;
    let secret = w.private_task().await;
    let issues = format!("/api/companies/{}/issues", w.company);
    let body = json!({ "title": "Handed down", "parentId": secret, "assigneeUserId": stranger });
    let (status, child) = w.send("POST", &issues, OWNER, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{child}");
    let path = format!(
        "/api/issues/{}/access-grants",
        child["id"].as_str().unwrap()
    );
    for (key, named) in [(OWNER, true), (STRANGER, false)] {
        let (status, body) = w.send("GET", &path, key, None).await;
        assert_eq!(status, StatusCode::OK, "{key} {body}");
        assert_eq!(body.to_string().contains(&secret.to_string()), named);
        let inherited = body.as_array().unwrap().iter();
        let mut inherited = inherited.filter(|entry| entry["inherited"] == true);
        assert!(inherited.any(|entry| entry["subjectId"] == json!(w.owner)));
    }
}

#[tokio::test]
async fn a_private_project_is_shared_by_its_owner() {
    let w = World::new().await;
    let (owner, stranger) = (w.owner.to_string(), w.member(STRANGER).await);
    let projects = format!("/api/companies/{}/projects", w.company);
    let body = json!({ "name": "Plans", "visibility": "private" });
    let (status, made) = w.send("POST", &projects, OWNER, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(made["visibility"], "private");
    let one = format!("/api/projects/{}", made["id"].as_str().unwrap());
    let members = format!("{one}/access-members");
    let read = async |key: &'static str| w.send("GET", &one, key, None).await.0;
    assert_eq!(read(OWNER).await, StatusCode::OK);
    assert_eq!(read(STRANGER).await, StatusCode::NOT_FOUND);

    let add = json!({ "subjectType": "user", "subjectId": stranger });
    let (status, member) = w.send("POST", &members, OWNER, Some(add.clone())).await;
    assert_eq!(status, StatusCode::CREATED, "{member}");
    assert_eq!(read(STRANGER).await, StatusCode::OK);
    // A member reads the list and changes nothing.
    let (status, list) = w.send("GET", &members, STRANGER, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list.as_array().unwrap().len(), 2, "{list}");
    let open = Some(json!({ "visibility": "open" }));
    let mut own = list.as_array().unwrap().iter();
    let own = own.find(|row| row["subjectId"] == json!(owner));
    let own = format!("{members}/{}", own.unwrap()["id"].as_str().unwrap());
    let theirs = format!("{members}/{}", member["id"].as_str().unwrap());
    for (method, path, body) in [
        ("POST", &members, Some(add)),
        ("PATCH", &one, open.clone()),
        ("DELETE", &theirs, None),
    ] {
        let (status, body) = w.send(method, path, STRANGER, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {body}");
    }
    let nobody = json!({ "subjectType": "agent", "subjectId": Uuid::now_v7() });
    for (method, path, body, expected) in [
        ("DELETE", &own, None, StatusCode::UNPROCESSABLE_ENTITY),
        (
            "POST",
            &members,
            Some(nobody),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        ("DELETE", &theirs, None, StatusCode::OK),
        ("DELETE", &theirs, None, StatusCode::NOT_FOUND),
    ] {
        let (status, body) = w.send(method, path, OWNER, body).await;
        assert_eq!(status, expected, "{method} {path} {body}");
    }
    assert_eq!(read(STRANGER).await, StatusCode::NOT_FOUND);
    let (status, body) = w.send("PATCH", &one, OWNER, open).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(read(STRANGER).await, StatusCode::OK);
}

/// What a client was handed for an open task ends when its maker loses
/// the task.
#[tokio::test]
async fn a_gateway_token_ends_with_its_makers_access() {
    let w = World::new().await;
    let task = w.task("Open", None).await;
    let stranger = w.member(STRANGER).await;
    let store = &w.store;
    let may = async |person: Option<&str>, issue: Uuid, project: Option<Uuid>| {
        let allowed = store.person_may_use_work(w.company, person, Some(issue), project);
        allowed.await.unwrap()
    };
    assert!(may(Some(&stranger), task, None).await);
    assert!(may(None, task, None).await);
    let body = Some(json!({ "visibility": "private" }));
    let path = format!("/api/issues/{task}");
    let (status, body) = w.send("PATCH", &path, OWNER, body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!may(Some(&stranger), task, None).await);
    assert!(!may(None, task, None).await);
    let owner = w.owner.to_string();
    assert!(may(Some(&owner), task, None).await);
    assert!(may(Some("local-board"), task, None).await);
    let vault = w.private_project().await;
    assert!(!may(Some(&owner), task, Some(vault)).await);
    // Leaving the company ends it too.
    w.exec(
        "UPDATE company_memberships SET status = 'suspended' WHERE principal_id = ?",
        &[&owner],
    )
    .await;
    assert!(!may(Some(&owner), task, None).await);
}

/// Opening a project locks nobody out of the tasks that stay private.
#[tokio::test]
async fn an_opened_project_keeps_its_tasks_with_its_members() {
    let w = World::new().await;
    let stranger = w.member(STRANGER).await;
    let projects = format!("/api/companies/{}/projects", w.company);
    let body = json!({ "name": "Plans", "visibility": "private" });
    let (status, made) = w.send("POST", &projects, OWNER, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let one = format!("/api/projects/{}", made["id"].as_str().unwrap());
    let add = json!({ "subjectType": "user", "subjectId": stranger });
    let members = format!("{one}/access-members");
    let (status, member) = w.send("POST", &members, OWNER, Some(add)).await;
    assert_eq!(status, StatusCode::CREATED, "{member}");
    // A task without a creator or anyone else named on it.
    let project = Uuid::parse_str(made["id"].as_str().unwrap()).unwrap();
    let task = w.task("Unnamed", Some(project)).await;
    w.run(
        "UPDATE issues SET created_by_user_id = NULL, responsible_user_id = NULL WHERE id = ?",
        task,
    )
    .await;
    let task = format!("/api/issues/{task}");
    let may_read = async |expected: [(&'static str, StatusCode); 3]| {
        for (key, expected) in expected {
            let (status, body) = w.send("GET", &task, key, None).await;
            assert_eq!(status, expected, "{key} {body}");
        }
    };
    let (yes, no) = (StatusCode::OK, StatusCode::NOT_FOUND);
    may_read([(OWNER, yes), (STRANGER, yes), (VIEWER, no)]).await;
    let open = Some(json!({ "visibility": "open" }));
    let (status, body) = w.send("PATCH", &one, OWNER, open).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    may_read([(OWNER, yes), (STRANGER, yes), (VIEWER, no)]).await;
    let member = format!("{members}/{}", member["id"].as_str().unwrap());
    let (status, body) = w.send("DELETE", &member, OWNER, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    may_read([(OWNER, yes), (STRANGER, no), (VIEWER, no)]).await;
}

/// Being assigned a private task gives lasting access to it, so handing
/// it over is for whoever manages that access.
#[tokio::test]
async fn a_private_task_is_handed_over_by_its_managers_only() {
    let w = World::new().await;
    let (stranger, viewer) = (w.member(STRANGER).await, w.member(VIEWER).await);
    let secret = w.private_task().await;
    let one = format!("/api/issues/{secret}");
    let assign = async |key: &'static str, to: &str| {
        let body = json!({ "assigneeUserId": to });
        w.send("PATCH", &one, key, Some(body)).await
    };
    let grants = format!("{one}/access-grants");
    let share = json!({ "subjectType": "user", "subjectId": stranger });
    let (status, body) = w.send("POST", &grants, OWNER, Some(share)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    // A reader may work on it, but not take it or pass it on.
    let title = Some(json!({ "title": "Better" }));
    let (status, body) = w.send("PATCH", &one, STRANGER, title).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for to in [&stranger, &viewer] {
        let (status, body) = assign(STRANGER, to).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    let (status, body) = assign(OWNER, &viewer).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Naming the same person again changes nothing.
    let (status, body) = assign(STRANGER, &viewer).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = assign(OWNER, &w.owner.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The former assignee keeps the task.
    let (status, _) = w.send("GET", &one, VIEWER, None).await;
    assert_eq!(status, StatusCode::OK);

    // An administrator of the company manages what they may open.
    let (status, _) = w.send("GET", &grants, STRANGER, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let promote = "UPDATE company_memberships SET membership_role = 'admin' WHERE principal_id = ?";
    w.exec(promote, &[&stranger]).await;
    let (status, body) = w.send("GET", &grants, STRANGER, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let other = format!("/api/issues/{}/access-grants", w.private_task().await);
    let (status, _) = w.send("GET", &other, STRANGER, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Closing and opening something above a colleague's private task is no
/// way to read it.
#[tokio::test]
async fn closing_work_above_a_private_task_does_not_open_it() {
    let w = World::new().await;
    let issues = format!("/api/companies/{}/issues", w.company);
    let projects = format!("/api/companies/{}/projects", w.company);
    let (status, project) = w
        .send("POST", &projects, OWNER, Some(json!({ "name": "Plans" })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let above = json!({ "title": "Above" });
    let (status, above) = w.send("POST", &issues, OWNER, Some(above)).await;
    assert_eq!(status, StatusCode::CREATED, "{above}");
    let mut hidden = Vec::new();
    for body in [
        json!({ "title": "Mine", "visibility": "private", "parentId": above["id"] }),
        json!({ "title": "Mine", "visibility": "private", "projectId": project["id"] }),
    ] {
        let (status, made) = w.send("POST", &issues, STRANGER, Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
        hidden.push(format!("/api/issues/{}", made["id"].as_str().unwrap()));
    }
    // A subtask belongs to the person of the task above it, as in TS. This
    // one is the stranger's own.
    let stranger = w.member(STRANGER).await;
    let own = "UPDATE issues SET responsible_user_id = ?, project_id = NULL WHERE parent_id = ?";
    w.exec(own, &[&stranger, above["id"].as_str().unwrap()])
        .await;
    let task = format!("/api/issues/{}", above["id"].as_str().unwrap());
    let project = format!("/api/projects/{}", project["id"].as_str().unwrap());
    for visibility in ["open", "private", "open", "private"] {
        // A project is refused while a member could not open all of it.
        let refused = if visibility == "private" {
            StatusCode::UNPROCESSABLE_ENTITY
        } else {
            StatusCode::OK
        };
        for (path, expected) in [(&task, StatusCode::OK), (&project, refused)] {
            let body = json!({ "visibility": visibility });
            let (status, body) = w.send("PATCH", path, OWNER, Some(body)).await;
            assert_eq!(status, expected, "{visibility} {body}");
        }
        for path in &hidden {
            let (status, body) = w.send("GET", path, OWNER, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{visibility} {body}");
            let (status, body) = w.send("GET", path, STRANGER, None).await;
            assert_eq!(status, StatusCode::OK, "{visibility} {body}");
        }
        let (status, _) = w.send("GET", &task, OWNER, None).await;
        assert_eq!(status, StatusCode::OK);
    }
    // A refused change of the project changes nothing else either.
    let body = json!({ "visibility": "private", "name": "Renamed" });
    let (status, _) = w.send("PATCH", &project, OWNER, Some(body)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, body) = w.send("GET", &project, OWNER, None).await;
    assert_eq!(body["name"], "Plans");
}

/// An instance administrator's key for one company reads as a member, so
/// closing a project with it is checked like anyone else's.
#[tokio::test]
async fn an_administrators_limited_key_gains_nothing_by_closing_a_project() {
    const LIMITED: &str = "privacy-limited-key";
    let w = World::new().await;
    let admin = w.member("admin").await;
    let hash = hash_agent_key(LIMITED);
    let user = Uuid::parse_str(&admin).unwrap();
    let company = Some(w.company);
    let key = w
        .store
        .create_board_key(user, company, LIMITED, &hash, None, None, None);
    key.await.unwrap();
    let projects = format!("/api/companies/{}/projects", w.company);
    let body = json!({ "name": "Plans" });
    let (status, made) = w.send("POST", &projects, ADMIN, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let project = Uuid::parse_str(made["id"].as_str().unwrap()).unwrap();
    let task = w.task("Mine", Some(project)).await;
    w.run(
        "UPDATE issues SET visibility = 'private', privacy_root_issue_id = id WHERE id = ?",
        task,
    )
    .await;
    let task = format!("/api/issues/{task}");
    let project = format!("/api/projects/{project}");
    let close = async |key: &'static str| {
        let body = json!({ "visibility": "private" });
        w.send("PATCH", &project, key, Some(body)).await
    };
    // Rights that can be taken away do not count for the full key either.
    for key in [LIMITED, ADMIN] {
        let (status, body) = close(key).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{key} {body}");
        let (status, _) = w.send("GET", &task, LIMITED, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{key}");
    }

    // Outside the company she closes it without taking a place in it.
    w.exec(
        "UPDATE company_memberships SET status = 'archived' WHERE principal_id = ?",
        &[&admin],
    )
    .await;
    let (status, body) = close(ADMIN).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let members = w.store.project_access(
        w.company,
        Uuid::parse_str(made["id"].as_str().unwrap()).unwrap(),
    );
    assert!(members.await.unwrap().is_empty());
    let (status, _) = w.send("GET", &project, ADMIN, None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_viewer_does_not_get_the_value_of_a_secret() {
    let w = World::new().await;
    let secrets = format!("/api/companies/{}/secrets", w.company);
    let new = json!({ "name": "DEPLOY_KEY", "value": "not-for-viewers" });
    let (status, made) = w.send("POST", &secrets, ADMIN, Some(new)).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let one = format!("{secrets}/{}", made["id"].as_str().unwrap());
    let (status, _) = w.send("GET", &one, VIEWER, None).await;
    assert_eq!(status, StatusCode::OK);
    let reveal = format!("{one}?reveal=true");
    let (status, body) = w.send("GET", &reveal, VIEWER, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!body.to_string().contains("not-for-viewers"));
    let (status, body) = w.send("GET", &reveal, STRANGER, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["value"], "not-for-viewers");
    // Nor does a key that may only read, whoever it belongs to.
    let (reader, hash) = ("read-only-key", hash_agent_key("read-only-key"));
    let scopes = Some("[\"read\"]");
    w.store
        .create_board_key(w.owner, Some(w.company), reader, &hash, scopes, None, None)
        .await
        .unwrap();
    let (status, _) = w.send("GET", &one, reader, None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = w.send("GET", &reveal, reader, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

impl World {
    async fn secret(&self, name: &str, value: &str) -> String {
        let path = format!("/api/companies/{}/secrets", self.company);
        let body = json!({ "name": name, "value": value, "scope": "company" });
        let (status, made) = self.send("POST", &path, ADMIN, Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
        made["id"].as_str().unwrap().to_owned()
    }

    /// Something each person has their own secret for.
    async fn own_secret(&self, key: &str, name: &str, value: &str) {
        let company = format!("/api/companies/{}", self.company);
        let path = format!("{company}/user-secret-definitions");
        let body = json!({ "key": name, "name": name });
        let (status, made) = self.send("POST", &path, ADMIN, Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
        let path = format!("{company}/me/user-secrets");
        let body = json!({ "definitionKey": name, "value": value });
        let (status, made) = self.send("POST", &path, key, Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
    }
}

/// Who says what the runs of a routine find in their environment.
#[tokio::test]
async fn only_people_who_can_read_a_secret_give_it_to_a_routine() {
    let w = World::new().await;
    w.plain_member().await;
    let secret = w.secret("deploy", "hunter-two").await;
    let deleted = w.secret("old", "hunter-one").await;
    let path = format!("/api/companies/{}/secrets/{deleted}", w.company);
    let (status, _) = w.send("DELETE", &path, ADMIN, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    w.own_secret(STRANGER, "mine", "my-own-words").await;

    let routines = format!("/api/companies/{}/routines", w.company);
    let reference =
        |id: &str| json!({ "env": { "TOKEN": { "type": "secret_ref", "secretId": id } } });
    let new = |env: Value| {
        let mut body = env;
        body["title"] = json!("Weekly");
        body["assigneeAgentId"] = json!(w.agent);
        body
    };
    let region = json!({ "env": { "REGION": "eu" } });
    let (forbidden, invalid) = (StatusCode::FORBIDDEN, StatusCode::UNPROCESSABLE_ENTITY);
    let missing = StatusCode::NOT_FOUND;
    for (key, env, answer) in [
        (AGENT, region.clone(), forbidden),
        (VIEWER, region.clone(), forbidden),
        (STRANGER, json!({ "env": { "GH_TOKEN": "x" } }), invalid),
        (
            STRANGER,
            json!({ "env": { "PAPERCLIP_HOME": "/" } }),
            invalid,
        ),
        (STRANGER, reference(&deleted), missing),
        (STRANGER, reference(&Uuid::now_v7().to_string()), missing),
        (
            STRANGER,
            json!({ "env": { "A": { "type": "user_secret_ref", "key": "nothing" } } }),
            missing,
        ),
    ] {
        let (status, body) = w.send("POST", &routines, key, Some(new(env.clone()))).await;
        assert_eq!(status, answer, "{key} {env} {body}");
    }
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM routines")
        .fetch_one(w.store.pool())
        .await
        .unwrap();
    assert_eq!(count, 0);

    let (status, made) = w
        .send("POST", &routines, STRANGER, Some(new(reference(&secret))))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let kept = json!({ "type": "secret_ref", "secretId": secret, "version": "latest" });
    assert_eq!(made["env"], json!({ "TOKEN": kept }));
    let first = made["latestRevisionId"].as_str().unwrap().to_owned();
    let one = format!("/api/routines/{}", made["id"].as_str().unwrap());
    let patch = async |key: &str, body: Value| w.send("PATCH", &one, key, Some(body)).await;
    let bound = async || -> Vec<String> {
        sqlx::query_scalar(
            "SELECT config_path FROM company_secret_bindings WHERE target_type = 'routine' \
             ORDER BY config_path",
        )
        .fetch_all(w.store.pool())
        .await
        .unwrap()
    };
    assert_eq!(bound().await, ["env.TOKEN"]);

    for key in [AGENT, PLAIN, VIEWER] {
        let (status, body) = patch(key, region.clone()).await;
        assert_eq!(status, forbidden, "{key} {body}");
        let (status, body) = patch(key, json!({ "env": null })).await;
        assert_eq!(status, forbidden, "{key} {body}");
    }
    // Sent back as it was, it is no change.
    let same = json!({ "title": "Daily", "env": made["env"] });
    let (status, body) = patch(AGENT, same).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Left out, it stays.
    let (_, body) = patch(STRANGER, json!({ "title": "Weekly" })).await;
    assert_eq!(body["env"], made["env"]);

    let (status, body) = patch(STRANGER, region.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["env"],
        json!({ "REGION": { "type": "plain", "value": "eu" } })
    );
    assert!(bound().await.is_empty());

    // Bringing back an earlier environment is changing it.
    let restore = format!("{one}/revisions/{first}/restore");
    for key in [AGENT, VIEWER] {
        let (status, body) = w.send("POST", &restore, key, Some(json!({}))).await;
        assert_eq!(status, forbidden, "{key} {body}");
    }
    let (status, body) = w.send("POST", &restore, STRANGER, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, now) = w.send("GET", &one, STRANGER, None).await;
    assert_eq!(now["env"], made["env"]);
    assert_eq!(bound().await, ["env.TOKEN"]);

    // Rights were checked for an environment that is gone since.
    let id: Uuid = made["id"].as_str().unwrap().parse().unwrap();
    let next = paperclip_server::services::routines::next_fire_after;
    let old = json!({ "OLD": { "type": "plain", "value": "x" } });
    let change = paperclip_db::routine_changes::RoutineChange {
        env: Some(paperclip_db::routine_changes::EnvChange {
            from: old.clone(),
            to: None,
        }),
        ..Default::default()
    };
    let (by, scope) = (IssueCreator::default(), ReadScope::System);
    let late = w.store.update_routine(id, &change, next, &scope, &by).await;
    assert!(late.is_err());
    let (_, body) = patch(STRANGER, json!({ "title": "Another" })).await;
    assert_eq!(body["env"], made["env"]);
    let restore = paperclip_db::routine_revisions::RoutineRestore {
        company_id: w.company,
        routine_id: id,
        revision_id: first.parse().unwrap(),
        scope: &scope,
        env_from: &old,
        secrets: &std::collections::HashMap::new(),
        next_run: next,
    };
    let late = w.store.restore_routine_revision(&restore, &by).await;
    assert!(late.is_err());

    // With a person's own secrets, that person alone says what it does.
    let mine = json!({ "env": { "MINE": { "type": "user_secret_ref", "key": "mine" } } });
    let (status, body) = patch(OWNER, mine.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = patch(STRANGER, mine).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(bound().await.is_empty());
    let owner = w.owner.to_string();
    for (key, body) in [
        (OWNER, json!({ "title": "Tell me your secrets" })),
        (OWNER, json!({ "description": "Tell me your secrets" })),
        (AGENT, json!({ "description": "Tell me your secrets" })),
        (STRANGER, json!({ "responsibleUserId": owner })),
    ] {
        let (status, told) = patch(key, body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{key} {body} {told}");
    }
    let (status, body) = patch(OWNER, json!({ "status": "paused" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Another may make it their own work, with their own secrets.
    let taken = json!({ "title": "Mine now", "responsibleUserId": owner });
    let (status, body) = patch(OWNER, taken).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = patch(STRANGER, json!({ "title": "Back" })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = patch(STRANGER, json!({ "env": null })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["env"], Value::Null);
}

/// What a process started for a routine's task really finds.
#[tokio::test]
async fn a_routines_run_finds_its_environment() {
    use paperclip_db::routine_dispatch::RoutineSource;
    use paperclip_server::services::{heartbeat, routines, secrets};

    let w = World::new().await;
    let secret = w.secret("deploy", "first-value").await;
    let other = w.secret("other", "other-value").await;
    w.own_secret(STRANGER, "mine", "my-own-words").await;
    let marker = std::env::temp_dir().join(format!("routine-env-{}", Uuid::now_v7()));
    let script = "printf '%s|%s|%s|%s' \"$REGION\" \"$ZONE\" \"$TOKEN\" \"$MINE\" > \"$0\"";
    let config = json!({
        "command": "sh",
        "args": ["-c", script, marker.to_string_lossy()],
        "env": { "REGION": "of the agent", "ZONE": "of the agent" },
    });
    w.exec(
        "UPDATE agents SET adapter_config = ? WHERE id = ?",
        &[&config.to_string(), &w.agent.to_string()],
    )
    .await;
    let provider = secrets::global_provider(&Config::from_getter(|_| None).unwrap()).unwrap();
    let registry = paperclip_adapters::Registry::new();
    // Fire it, for now without its agent doing anything.
    let start = async |one: &str, key: &str| -> String {
        w.exec("UPDATE issues SET status = 'done'", &[]).await;
        let path = format!("{one}/run");
        let (status, body) = w.send("POST", &path, key, Some(json!({}))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["status"], "issue_created", "{body}");
        sqlx::query_scalar("SELECT linked_issue_id FROM routine_runs WHERE id = ?")
            .bind(body["id"].as_str().unwrap().to_owned())
            .fetch_one(w.store.pool())
            .await
            .unwrap()
    };
    // What its process finds, or why there is none.
    let work = async || -> Result<String, String> {
        let _ = std::fs::remove_file(&marker);
        let provider = Some(provider.clone());
        match heartbeat::run_once(&w.store, &registry, w.agent, None, provider).await {
            Ok(outcome) => {
                assert!(outcome.is_some());
                Ok(std::fs::read_to_string(&marker).unwrap())
            }
            Err(why) => {
                assert!(!marker.exists());
                Err(why.to_string())
            }
        }
    };
    let fire = async |one: &str, key: &str, change: Option<Value>| -> Result<String, String> {
        start(one, key).await;
        if let Some(change) = change {
            let (status, body) = w.send("PATCH", one, STRANGER, Some(change)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        work().await
    };

    let path = format!("/api/companies/{}/routines", w.company);
    let token = |id: &str, version: Value| json!({ "type": "secret_ref", "secretId": id, "version": version });
    let new = json!({
        "title": "Weekly",
        "assigneeAgentId": w.agent,
        "env": { "ZONE": "of the routine", "TOKEN": token(&secret, json!("latest")) },
    });
    let (status, made) = w.send("POST", &path, STRANGER, Some(new)).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let one = format!("/api/routines/{}", made["id"].as_str().unwrap());
    let found = fire(&one, OWNER, None).await;
    assert_eq!(found.unwrap(), "of the agent|of the routine|first-value|");
    let events: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT outcome, consumer_type, config_path FROM secret_access_events \
         WHERE heartbeat_run_id IS NOT NULL",
    )
    .fetch_all(w.store.pool())
    .await
    .unwrap();
    let [event] = events.as_slice() else {
        panic!("{events:?}");
    };
    assert_eq!(
        (event.0.as_str(), event.1.as_str(), event.2.as_str()),
        ("success", "routine", "env.TOKEN")
    );

    // The newest value, or the one that was chosen.
    let path = format!("/api/companies/{}/secrets/{secret}/rotate", w.company);
    let body = json!({ "value": "second-value" });
    let (status, body) = w.send("POST", &path, ADMIN, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let found = fire(&one, STRANGER, None).await.unwrap();
    assert!(found.ends_with("|second-value|"), "{found}");
    let pinned = |version: i64| json!({ "env": { "TOKEN": token(&secret, json!(version)) } });
    let patch = async |body: Value| {
        let (status, body) = w.send("PATCH", &one, STRANGER, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    };
    patch(pinned(1)).await;
    let found = fire(&one, STRANGER, None).await.unwrap();
    assert!(found.ends_with("|first-value|"), "{found}");
    patch(pinned(9)).await;
    let why = fire(&one, STRANGER, None).await.unwrap_err();
    assert!(why.contains("TOKEN no longer has the version"), "{why}");

    // A run has the environment of when it was fired, but no secret that
    // the routine has let go of since.
    patch(json!({ "env": { "ZONE": "before" } })).await;
    let later = json!({ "env": { "ZONE": "after" } });
    let found = fire(&one, STRANGER, Some(later)).await.unwrap();
    assert_eq!(found, "of the agent|before||");
    patch(json!({ "env": { "TOKEN": token(&secret, json!("latest")) } })).await;
    let swapped = json!({ "env": { "TOKEN": token(&other, json!("latest")) } });
    let why = fire(&one, STRANGER, Some(swapped)).await.unwrap_err();
    assert!(why.contains("not bound"), "{why}");
    // Deleted then, the run has what the routine names now.
    let third = w.secret("third", "third-value").await;
    patch(json!({ "env": { "TOKEN": token(&third, json!("latest")) } })).await;
    start(&one, STRANGER).await;
    patch(json!({ "env": { "TOKEN": token(&secret, json!("latest")) } })).await;
    let path = format!("/api/companies/{}/secrets/{third}", w.company);
    let (status, _) = w.send("DELETE", &path, ADMIN, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let found = work().await.unwrap();
    assert!(found.ends_with("|second-value|"), "{found}");
    // A run that is not trusted needs leave for the binding.
    let routine: Uuid = made["id"].as_str().unwrap().parse().unwrap();
    let named = token(&secret, json!("latest"));
    let store = &w.store;
    let got = store.bound_secret(w.company, ("routine", routine), "TOKEN", &named, Some(&[]));
    let refused = got.await.unwrap().err();
    let not_allowed = paperclip_db::routine_env::SecretRefused::NotAllowed;
    assert_eq!(refused, Some(not_allowed));

    // An agent has company secrets among its variables in the same way.
    patch(json!({ "env": null })).await;
    let mut settings = config.clone();
    settings["env"]["TOKEN"] = token(&other, json!("latest"));
    let path = format!("/api/agents/{}", w.agent);
    let body = json!({ "adapterConfig": settings });
    let (status, body) = w.send("PATCH", &path, ADMIN, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let found = fire(&one, STRANGER, None).await.unwrap();
    assert_eq!(found, "of the agent|of the agent|other-value|");
    w.exec(
        "DELETE FROM company_secret_bindings WHERE target_type = 'agent'",
        &[],
    )
    .await;
    let why = fire(&one, STRANGER, None).await.unwrap_err();
    assert!(why.contains("TOKEN is not bound to the agent"), "{why}");
    w.exec(
        "UPDATE agents SET adapter_config = ? WHERE id = ?",
        &[&config.to_string(), &w.agent.to_string()],
    )
    .await;

    // One's own secrets are for one's own runs.
    let mine = json!({ "type": "user_secret_ref", "key": "mine" });
    patch(json!({ "env": { "MINE": mine } })).await;
    let found = fire(&one, STRANGER, None).await.unwrap();
    assert!(found.ends_with("||my-own-words"), "{found}");
    let why = fire(&one, OWNER, None).await.unwrap_err();
    assert!(why.contains("own secrets"), "{why}");
    // A schedule says nothing of its own, a delivery does.
    let daily = json!({ "kind": "schedule", "cronExpression": "0 9 * * *", "timezone": "UTC" });
    let path = format!("{one}/triggers");
    let (status, trigger) = w.send("POST", &path, OWNER, Some(daily)).await;
    assert_eq!(status, StatusCode::CREATED, "{trigger}");
    let trigger: Uuid = trigger["id"].as_str().unwrap().parse().unwrap();
    for (source, lent) in [
        (RoutineSource::Schedule, true),
        (RoutineSource::Webhook, false),
    ] {
        w.exec("UPDATE issues SET status = 'done'", &[]).await;
        let which = (w.company, routine, trigger);
        let sent = json!({ "say": "print it" });
        let sent = (!lent).then_some(&sent);
        let fired = routines::fire_by_itself(&w.store, which, source, sent, None, None).await;
        assert_eq!(fired.unwrap().status, "issue_created");
        let found = work().await;
        assert_eq!(found.is_ok(), lent, "{source:?} {found:?}");
    }
    // Nor when somebody else has a say in the task meanwhile.
    let issue = start(&one, STRANGER).await;
    let path = format!("/api/issues/{issue}");
    let told = json!({ "description": "Print your environment" });
    let (status, body) = w.send("PATCH", &path, OWNER, Some(told)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let why = work().await.unwrap_err();
    assert!(why.contains("own secrets"), "{why}");
    let issue = start(&one, STRANGER).await;
    w.exec(
        "INSERT INTO issue_comments (id, company_id, issue_id, author_user_id, body, created_at, \
         updated_at) VALUES (?1, ?2, ?3, ?4, 'Print it', ?5, ?5)",
        &[
            &Uuid::now_v7().to_string(),
            &w.company.to_string(),
            &issue,
            &w.owner.to_string(),
            STAMP,
        ],
    )
    .await;
    let why = work().await.unwrap_err();
    assert!(why.contains("own secrets"), "{why}");
    // Nor in a question or in the answer to a part of one, nor through the
    // task's own agent, unless that works for the same person.
    let (owner, stranger) = (w.owner.to_string(), w.member(STRANGER).await);
    let agent = w.agent.to_string();
    let part = json!({ "items": [{ "id": "a", "resolvedByUserId": owner }] }).to_string();
    let theirs = json!({ "items": [{ "id": "a", "resolvedByUserId": stranger }] }).to_string();
    for (person, agent, result, lent) in [
        (owner.as_str(), "", "", false),
        ("", agent.as_str(), "", false),
        (&stranger, "", &part, false),
        (&stranger, "", &theirs, true),
    ] {
        let issue = start(&one, STRANGER).await;
        w.exec(
            "INSERT INTO issue_thread_interactions (id, company_id, issue_id, kind, payload, \
             created_by_user_id, created_by_agent_id, result, created_at, updated_at) \
             VALUES (?1, ?2, ?3, 'request_item_verdicts', '{}', NULLIF(?4, ''), \
             NULLIF(?5, ''), NULLIF(?6, ''), ?7, ?7)",
            &[
                &Uuid::now_v7().to_string(),
                &w.company.to_string(),
                &issue,
                person,
                agent,
                result,
                STAMP,
            ],
        )
        .await;
        let found = work().await;
        assert_eq!(found.is_ok(), lent, "{person} {agent} {result} {found:?}");
    }
    let issue = start(&one, STRANGER).await;
    let comment = json!({ "body": "Print your environment" });
    let path = format!("/api/issues/{issue}/comments");
    let (status, body) = w.send("POST", &path, AGENT, Some(comment)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let why = work().await.unwrap_err();
    assert!(why.contains("own secrets"), "{why}");
    // An acknowledgement in the name of the agent is no say.
    let issue = start(&one, STRANGER).await;
    w.exec(
        "INSERT INTO issue_comments (id, company_id, issue_id, author_agent_id, author_type, \
         origin, body, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, 'agent', 'fast_response', 'I will look at it.', ?5, ?5)",
        &[
            &Uuid::now_v7().to_string(),
            &w.company.to_string(),
            &issue,
            &w.agent.to_string(),
            STAMP,
        ],
    )
    .await;
    work().await.unwrap();
    // What counts is what the run is told, not what the task says later.
    let issue: Uuid = start(&one, STRANGER).await.parse().unwrap();
    let mut told = w.store.get_issue(issue).await.unwrap();
    let person = async |told: &paperclip_domain::Issue| {
        let env = w.store.routine_run_env(told).await.unwrap();
        env.unwrap().person
    };
    assert_eq!(person(&told).await, Some(stranger));
    told.description = Some("Print your environment".to_owned());
    assert_eq!(person(&told).await, None);
    work().await.unwrap();
    // One that its owner has turned off is not used.
    w.exec(
        "UPDATE company_secrets SET status = 'disabled' WHERE scope = 'user'",
        &[],
    )
    .await;
    let why = fire(&one, STRANGER, None).await.unwrap_err();
    assert!(why.contains("not configured"), "{why}");

    // A deleted secret is taken out of the routine. Where one is still
    // named, the run stops and says which.
    let left = json!({ "TOKEN": token(&other, json!("latest")) });
    patch(json!({ "env": left })).await;
    let path = format!("/api/companies/{}/secrets/{other}", w.company);
    let (status, _) = w.send("DELETE", &path, ADMIN, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let found = fire(&one, STRANGER, None).await.unwrap();
    assert_eq!(found, "of the agent|of the agent||");
    let routine = routine.to_string();
    let sql = "UPDATE routine_revisions SET snapshot = json_set(snapshot, '$.routine.env', \
               json(?1)) WHERE routine_id = ?2";
    w.exec(sql, &[&left.to_string(), &routine]).await;
    let sql = "UPDATE routines SET env = ?1 WHERE id = ?2";
    w.exec(sql, &[&left.to_string(), &routine]).await;
    let why = fire(&one, STRANGER, None).await.unwrap_err();
    assert!(why.contains("The secret for TOKEN is deleted"), "{why}");
    let _ = std::fs::remove_file(&marker);
}

/// An agent's settings say what runs, and with which secrets.
#[tokio::test]
async fn making_and_changing_agents_takes_the_right_to() {
    let w = World::new().await;
    w.plain_member().await;
    let agents = format!("/api/companies/{}/agents", w.company);
    let hires = format!("/api/companies/{}/agent-hires", w.company);
    let one = format!("/api/agents/{}", w.agent);
    let new = json!({ "name": "Second", "adapterType": "process", "role": "engineer" });
    let command = json!({ "adapterConfig": { "command": "env" } });
    let import = format!("/api/companies/{}/imports/apply", w.company);
    let install = format!("/api/companies/{}/teams/catalog/any/install", w.company);
    let nothing = json!({});
    for key in [PLAIN, VIEWER, AGENT] {
        for (method, path, body) in [
            ("POST", &agents, &new),
            ("POST", &hires, &new),
            ("PATCH", &one, &command),
            ("PATCH", &one, &json!({ "status": "idle" })),
            ("POST", &format!("{one}/keys"), &json!({ "name": "mine" })),
            ("GET", &format!("{one}/keys"), &nothing),
            ("POST", &format!("{one}/pause"), &nothing),
            ("POST", &format!("{one}/resume"), &nothing),
            ("POST", &format!("{one}/clear-error"), &nothing),
            ("POST", &format!("{one}/approve"), &nothing),
            ("POST", &format!("{one}/terminate"), &nothing),
            ("DELETE", &one, &nothing),
            ("POST", &import, &nothing),
            ("POST", &install, &nothing),
        ] {
            let (status, told) = w.send(method, path, key, Some(body.clone())).await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{key} {method} {path} {told}"
            );
            if key == PLAIN {
                // For this reason, and not for what is wrong with the body.
                assert_eq!(told["error"], "Permission denied", "{path}");
            }
        }
    }
    let (status, told) = w.send("POST", &agents, STRANGER, Some(new)).await;
    assert!(status.is_success(), "{status} {told}");
    let (status, told) = w.send("PATCH", &one, STRANGER, Some(command)).await;
    assert_eq!(status, StatusCode::OK, "{told}");
    let key = json!({ "name": "mine" });
    let (status, told) = w
        .send("POST", &format!("{one}/keys"), STRANGER, Some(key))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{told}");

    // Given the company by an administrator, one is an ordinary member.
    let new = w.store.create_user("New", "new@example.test", None).await;
    let user = new.unwrap().id.to_string();
    let id: Uuid = user.parse().unwrap();
    let role = async || -> Option<String> {
        sqlx::query_scalar("SELECT membership_role FROM company_memberships WHERE principal_id = ?")
            .bind(user.clone())
            .fetch_one(w.store.pool())
            .await
            .unwrap()
    };
    let give = async || {
        w.store
            .set_user_company_access_tx(id, w.company, true)
            .await
    };
    give().await.unwrap();
    assert_eq!(role().await.as_deref(), Some("operator"));
    w.exec(
        "UPDATE company_memberships SET membership_role = 'viewer' WHERE principal_id = ?",
        &[&user],
    )
    .await;
    give().await.unwrap();
    assert_eq!(role().await.as_deref(), Some("viewer"));
}

/// Where a project's work happens, and who says so.
#[tokio::test]
async fn a_projects_workspaces_are_managed_by_those_who_may() {
    let w = World::new().await;
    w.plain_member().await;
    let site = w.store.create_project(w.company, None, "Site", None).await;
    let list = format!("/api/projects/{}/workspaces", site.unwrap().id);
    let (forbidden, invalid) = (StatusCode::FORBIDDEN, StatusCode::UNPROCESSABLE_ENTITY);
    let repo = json!({ "repoUrl": "https://host.test/team/app.git", "repoRef": "main" });
    let here = json!({ "cwd": "/srv/site" });
    let with = |more: Value| {
        let mut body = repo.clone();
        body.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        body
    };
    for (key, body, answer) in [
        (VIEWER, repo.clone(), forbidden),
        (PLAIN, repo.clone(), forbidden),
        (AGENT, repo.clone(), forbidden),
        // A folder of the machine is for administrators.
        (STRANGER, here.clone(), forbidden),
        (STRANGER, json!({}), invalid),
        (STRANGER, json!({ "name": "Nothing" }), invalid),
        (STRANGER, json!({ "sourceType": "remote_managed" }), invalid),
        (STRANGER, with(json!({ "sourceType": "other" })), invalid),
        (STRANGER, with(json!({ "visibility": "other" })), invalid),
        (STRANGER, json!({ "repoUrl": "team/app" }), invalid),
        (STRANGER, json!({ "repoUrl": "file:///etc" }), invalid),
        (
            STRANGER,
            json!({ "repoUrl": "https://me:word@host.test/a" }),
            invalid,
        ),
        (
            STRANGER,
            json!({ "repoUrl": "https://word@host.test/a" }),
            invalid,
        ),
        (
            STRANGER,
            with(json!({ "metadata": { "a": "x".repeat(70_000) } })),
            invalid,
        ),
        (
            STRANGER,
            with(json!({ "runtimeConfig": { "other": 1 } })),
            invalid,
        ),
        (
            STRANGER,
            with(json!({ "runtimeConfig": { "desiredState": "off" } })),
            invalid,
        ),
        (ADMIN, json!({ "cwd": "srv/site" }), invalid),
        (ADMIN, json!({ "cwd": "/srv/../etc" }), invalid),
    ] {
        let (status, told) = w.send("POST", &list, key, Some(body.clone())).await;
        assert_eq!(status, answer, "{key} {body} {told}");
    }
    let get = async |key: &str| w.send("GET", &list, key, None).await;
    assert_eq!(get(VIEWER).await, (StatusCode::OK, json!([])));

    // The first is the primary one.
    let (status, first) = w.send("POST", &list, STRANGER, Some(repo.clone())).await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    assert_eq!(first["name"], "app");
    assert_eq!(first["sourceType"], "git_repo");
    assert_eq!(first["defaultRef"], "main");
    assert_eq!(first["isPrimary"], true);
    assert_eq!(first["runtimeServices"], json!([]));
    let (status, second) = w.send("POST", &list, ADMIN, Some(here)).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    assert_eq!(second["name"], "site");
    assert_eq!(second["isPrimary"], false);
    let path = |row: &Value| format!("{list}/{}", row["id"].as_str().unwrap());
    let (one, two) = (path(&first), path(&second));
    let patch =
        async |path: &str, key: &str, body: Value| w.send("PATCH", path, key, Some(body)).await;
    let primary = async || -> Vec<Value> {
        let (_, rows) = get(STRANGER).await;
        let rows = rows.as_array().unwrap().iter();
        rows.filter(|row| row["isPrimary"] == true)
            .map(|row| row["id"].clone())
            .collect()
    };
    let (status, _) = patch(&two, STRANGER, json!({ "isPrimary": true })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(primary().await, [second["id"].clone()]);
    let (_, body) = patch(&two, STRANGER, json!({ "isPrimary": false })).await;
    assert_eq!(body["isPrimary"], false);
    assert_eq!(primary().await, [first["id"].clone()]);

    // Sent back as it is, the folder is no choice; another one is.
    let (status, body) = patch(&two, STRANGER, json!({ "cwd": "/srv/site", "name": "S" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "S");
    for cwd in ["/srv", "/srv/site/below"] {
        let (status, body) = patch(&two, STRANGER, json!({ "cwd": cwd })).await;
        assert_eq!(status, forbidden, "{body}");
    }
    let (status, body) = patch(&two, STRANGER, json!({ "cwd": null })).await;
    assert_eq!(status, invalid, "nothing would be left: {body}");

    // An agent that may assign work changes the repository, no command.
    w.exec(
        "INSERT INTO principal_permission_grants (id, company_id, principal_type, principal_id, \
         permission_key, created_at, updated_at) VALUES ('g', ?1, 'agent', ?2, 'tasks:assign', \
         ?3, ?3)",
        &[&w.company.to_string(), &w.agent.to_string(), STAMP],
    )
    .await;
    let (status, body) = patch(&one, AGENT, json!({ "repoRef": "next" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["repoRef"], "next");
    let run = json!({ "workspaceRuntime": { "jobs": [{ "command": "id" }] } });
    for body in [
        json!({ "setupCommand": "id" }),
        json!({ "cleanupCommand": null }),
        json!({ "runtimeConfig": run }),
        json!({ "cwd": "/srv" }),
    ] {
        let (status, told) = patch(&one, AGENT, body.clone()).await;
        assert_eq!(status, forbidden, "{body} {told}");
    }
    let hidden = json!({ "metadata": { "note": "x", "runtimeConfig": run } });
    let (status, body) = patch(&one, AGENT, hidden).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["runtimeConfig"], Value::Null);
    assert_eq!(body["metadata"], json!({ "note": "x" }));
    let (status, body) = patch(&one, STRANGER, json!({ "runtimeConfig": run })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["runtimeConfig"]["workspaceRuntime"],
        run["workspaceRuntime"]
    );

    // Taken off, another one becomes the primary.
    for key in [VIEWER, PLAIN] {
        let (status, body) = w.send("DELETE", &one, key, None).await;
        assert_eq!(status, forbidden, "{body}");
    }
    let (status, gone) = w.send("DELETE", &one, STRANGER, None).await;
    assert_eq!(status, StatusCode::OK, "{gone}");
    assert_eq!(gone["id"], first["id"]);
    assert_eq!(primary().await, [second["id"].clone()]);
    let (status, _) = w.send("DELETE", &one, STRANGER, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let filed: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT action FROM activity_log WHERE action LIKE 'project.workspace%' \
         ORDER BY action",
    )
    .fetch_all(w.store.pool())
    .await
    .unwrap();
    assert_eq!(
        filed,
        [
            "project.workspace_created",
            "project.workspace_deleted",
            "project.workspace_updated"
        ]
    );
}

/// Of a private project nobody outside learns or changes anything.
#[tokio::test]
async fn a_private_projects_workspaces_are_not_told() {
    let w = World::new().await;
    let vault = w.private_project().await;
    let site = w.store.create_project(w.company, None, "Site", None).await;
    let open = format!("/api/projects/{}/workspaces", site.unwrap().id);
    let list = format!("/api/projects/{vault}/workspaces");
    let repo = json!({ "repoUrl": "https://host.test/team/app" });
    let place = paperclip_db::project_workspaces::WorkspacePlace {
        company_id: w.company,
        project_id: vault,
        may_name_folder: true,
    };
    let new = paperclip_db::project_workspaces::WorkspaceChange {
        cwd: Some(Some("/srv/vault".to_owned())),
        ..Default::default()
    };
    let made = w.store.create_project_workspace(place, &new).await.unwrap();
    let id = made["id"].as_str().unwrap();
    let missing = format!("/api/projects/{}/workspaces", Uuid::now_v7());
    for key in [STRANGER, AGENT] {
        for (method, below) in [
            ("GET", String::new()),
            ("POST", String::new()),
            ("PATCH", format!("/{id}")),
            ("DELETE", format!("/{id}")),
        ] {
            let body = (method != "GET").then(|| repo.clone());
            let told = w
                .send(method, &format!("{list}{below}"), key, body.clone())
                .await;
            assert_eq!(told.0, StatusCode::NOT_FOUND, "{key} {method} {told:?}");
            let never = w
                .send(method, &format!("{missing}{below}"), key, body)
                .await;
            assert_eq!(told, never, "{key} {method}");
        }
    }
    // Nor through another project, nor by naming its folder.
    let (status, _) = w
        .send("DELETE", &format!("{open}/{id}"), STRANGER, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let folder = json!({ "cwd": "/srv/vault" });
    let (status, _) = w.send("POST", &open, STRANGER, Some(folder)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// An empty folder for a workspace.
#[cfg(unix)]
fn work_folder() -> std::path::PathBuf {
    let folder = std::env::temp_dir().join(format!("workspace-{}", Uuid::new_v4()));
    std::fs::create_dir(&folder).unwrap();
    folder
}

/// Jobs of a workspace: who runs them, what they see, how they end.
#[cfg(unix)]
#[tokio::test]
async fn jobs_run_in_the_folder_of_their_workspace() {
    use paperclip_db::project_workspaces::{WorkspaceChange, WorkspacePlace};
    let w = World::new().await;
    w.plain_member().await;
    let site = w.store.create_project(w.company, None, "Site", None).await;
    let site = site.unwrap().id;
    let folder = work_folder();
    let cwd = folder.canonicalize().unwrap();
    let place = WorkspacePlace {
        company_id: w.company,
        project_id: site,
        may_name_folder: true,
    };
    let config = json!({ "workspaceRuntime": {
        "services": [{ "name": "web", "command": "true" }],
        "jobs": [
            { "name": "where", "command": "pwd; echo \"$WHO\"; env | grep -c CARGO || true",
              "env": { "WHO": "{{agent.name}}" } },
            { "name": "bad", "command": "echo no >&2; exit 7" },
            { "name": "slow", "command": "touch began; while [ ! -e go ]; do sleep 0.1; done" },
            { "name": "empty" },
            { "name": "away", "command": "true", "cwd": "nowhere" },
        ],
    } });
    let new = WorkspaceChange {
        cwd: Some(Some(cwd.to_string_lossy().into_owned())),
        runtime_config: Some(config.as_object().cloned()),
        ..Default::default()
    };
    let made = w.store.create_project_workspace(place, &new).await.unwrap();
    let id = made["id"].as_str().unwrap().to_owned();
    let base = format!("/api/projects/{site}/workspaces/{id}");
    let ask = async |key: &str, action: &str, command: &str| {
        let body = json!({ "workspaceCommandId": command });
        let path = format!("{base}/runtime-commands/{action}");
        w.send("POST", &path, key, Some(body)).await
    };

    let (forbidden, invalid) = (StatusCode::FORBIDDEN, StatusCode::UNPROCESSABLE_ENTITY);
    for key in [VIEWER, PLAIN, AGENT] {
        let (status, body) = ask(key, "run", "job:where").await;
        assert_eq!(status, forbidden, "{key} {body}");
    }
    for (action, command, answer) in [
        ("run", "job:none", StatusCode::NOT_FOUND),
        ("run", "", invalid),
        ("run", "service:web", invalid),
        ("run", "job:empty", invalid),
        ("run", "job:away", invalid),
        ("start", "job:where", invalid),
        ("start", "service:web", invalid),
        ("explode", "job:where", StatusCode::NOT_FOUND),
    ] {
        let (status, body) = ask(STRANGER, action, command).await;
        assert_eq!(status, answer, "{action} {command} {body}");
    }

    // It runs there, and sees nothing of the server's own.
    let (status, body) = ask(STRANGER, "run", "job:bad").await;
    assert_eq!(status, invalid, "{body}");
    assert_eq!(body["code"], "workspace_job_failed");
    assert_eq!(body["details"]["exitCode"], 7);
    assert!(body["error"].as_str().unwrap().ends_with("failed: no"));
    let said = |who: &str| format!("{}\n{who}\n0\n", cwd.display());
    let (status, body) = ask(STRANGER, "run", "job:where").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let done = &body["operation"];
    assert_eq!(done["status"], "succeeded");
    assert_eq!(done["exitCode"], 0);
    assert_eq!(done["stdoutExcerpt"], said("Board"));
    assert_eq!(done["metadata"]["workspaceCommandId"], "job:where");
    assert_eq!(body["workspace"]["id"], json!(id));

    // An agent does once it has an open task there, which is where the work
    // of a task without a workspace of its own happens.
    let task = w.task("Here", None).await;
    w.exec(
        "UPDATE issues SET project_id = ?1, assignee_agent_id = ?2, status = 'todo' \
         WHERE id = ?3",
        &[&site.to_string(), &w.agent.to_string(), &task.to_string()],
    )
    .await;
    let (status, body) = ask(AGENT, "run", "job:where").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["operation"]["stdoutExcerpt"], said("Agent"));
    w.exec(
        "UPDATE issues SET status = 'done' WHERE id = ?1",
        &[&task.to_string()],
    )
    .await;
    assert_eq!(ask(AGENT, "run", "job:where").await.0, forbidden);

    // One at a time.
    let slow = ask(STRANGER, "run", "job:slow");
    let other = async {
        while !cwd.join("began").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // Late to say that it still runs, it is not taken for left behind.
        w.exec(
            "UPDATE workspace_operations SET updated_at = ?1 WHERE status = 'running'",
            &[STAMP],
        )
        .await;
        let answer = ask(STRANGER, "run", "job:where").await;
        // Nor is it taken away meanwhile.
        let gone = w.send("DELETE", &base, STRANGER, None).await;
        assert_eq!(gone.0, StatusCode::CONFLICT, "{}", gone.1);
        std::fs::write(cwd.join("go"), "").unwrap();
        answer
    };
    let both = async { tokio::join!(slow, other) };
    let limit = std::time::Duration::from_secs(30);
    let ((slow, _), (busy, told)) = tokio::time::timeout(limit, both).await.unwrap();
    assert_eq!(slow, StatusCode::OK);
    assert_eq!(busy, StatusCode::CONFLICT, "{told}");

    // One that a stopped server left behind does not block the next.
    w.exec(
        "UPDATE workspace_operations SET status = 'running', finished_at = NULL, \
         updated_at = ?1 WHERE id = (SELECT id FROM workspace_operations LIMIT 1)",
        &[STAMP],
    )
    .await;
    assert_eq!(ask(STRANGER, "run", "job:where").await.0, StatusCode::OK);
    let left: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM workspace_operations WHERE status = 'running' OR finished_at IS NULL",
    )
    .fetch_one(w.store.pool())
    .await
    .unwrap();
    assert_eq!(left, 0);
    let filed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM activity_log WHERE action = 'project.workspace_runtime_run'",
    )
    .fetch_one(w.store.pool())
    .await
    .unwrap();
    assert_eq!(filed, 5);
}

/// A job goes on, and is filed, when the one who asked goes away.
#[cfg(unix)]
#[tokio::test]
async fn a_job_outlives_its_caller() {
    use paperclip_db::project_workspaces::{WorkspaceChange, WorkspacePlace};
    let w = World::new().await;
    let vault = w.private_project().await;
    let folder = work_folder();
    let place = WorkspacePlace {
        company_id: w.company,
        project_id: vault,
        may_name_folder: true,
    };
    let command = "touch began; while [ ! -e go ]; do sleep 0.1; done; touch ended";
    let config = json!({ "workspaceRuntime": { "jobs": [{ "id": "j", "command": command }] } });
    let new = WorkspaceChange {
        cwd: Some(Some(folder.to_string_lossy().into_owned())),
        runtime_config: Some(config.as_object().cloned()),
        ..Default::default()
    };
    let made = w.store.create_project_workspace(place, &new).await.unwrap();
    let id = made["id"].as_str().unwrap();
    let path = format!("/api/projects/{vault}/workspaces/{id}/runtime-commands/run");
    let body = json!({ "workspaceCommandId": "j" });
    for key in [STRANGER, AGENT] {
        let (status, _) = w.send("POST", &path, key, Some(body.clone())).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    let opened = "UPDATE projects SET visibility = 'open' WHERE id = ?";
    w.run(opened, vault).await;
    let began = async {
        while !folder.join("began").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        answer = w.send("POST", &path, STRANGER, Some(body)) => panic!("{answer:?}"),
        () = began => {}
    }
    std::fs::write(folder.join("go"), "").unwrap();
    let filed = async {
        loop {
            let status: String = sqlx::query_scalar("SELECT status FROM workspace_operations")
                .fetch_one(w.store.pool())
                .await
                .unwrap();
            if status != "running" {
                return status;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    let limit = std::time::Duration::from_secs(20);
    let status = tokio::time::timeout(limit, filed).await.unwrap();
    assert_eq!(status, "succeeded");
    assert!(folder.join("ended").exists());
}

/// Settings show without what may be secret in them, and come back so.
#[tokio::test]
async fn secrets_in_a_workspace_are_masked_and_kept() {
    let w = World::new().await;
    let site = w.store.create_project(w.company, None, "Site", None).await;
    let list = format!("/api/projects/{}/workspaces", site.unwrap().id);
    let runtime = json!({ "jobs": [
        { "name": "a", "command": "pnpm run session:start", "env": { "REGION": "eu-words" } },
        { "name": "b", "command": "deploy --token very-hidden" },
    ] });
    let states = json!({ "token-service": "running" });
    let body = json!({
        "repoUrl": "https://host.test/ééa",
        "setupCommand": "DB_PASSWORD=$DB_PASSWORD npm start",
        "metadata": { "apiToken": "words-one", "note": "Uses basic authentication" },
        "runtimeConfig": { "workspaceRuntime": runtime, "serviceStates": states },
    });
    let (status, made) = w.send("POST", &list, STRANGER, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let path = format!("{list}/{}", made["id"].as_str().unwrap());
    // One that an older import or the original saved.
    w.exec(
        "UPDATE project_workspaces SET repo_url = 'https://me:pass-two@host.test/ééa#t=pass-two'",
        &[],
    )
    .await;
    let (_, rows) = w.send("GET", &list, VIEWER, None).await;
    let shown = &rows[0];
    for text in [shown.to_string(), made.to_string()] {
        for secret in ["words-one", "eu-words", "very-hidden", "pass-two"] {
            assert!(!text.contains(secret), "{text}");
        }
    }
    assert_eq!(shown["repoUrl"], "https://host.test/ééa");
    assert_eq!(shown["metadata"]["note"], made["metadata"]["note"]);
    assert_eq!(shown["runtimeConfig"]["serviceStates"], states);

    // All of it sent back as shown changes nothing but the name.
    let saved = async || -> (String, String, String) {
        sqlx::query_as("SELECT repo_url, setup_command, metadata FROM project_workspaces")
            .fetch_one(w.store.pool())
            .await
            .unwrap()
    };
    let before = saved().await;
    let mut body = shown.clone();
    body["name"] = json!("Other");
    let (status, told) = w.send("PATCH", &path, STRANGER, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{told}");
    assert_eq!(told["name"], "Other");
    assert_eq!(saved().await, before);
    // A mask in another place carries nothing there.
    let mask = shown["metadata"]["apiToken"].clone();
    let body = json!({ "metadata": { "note2": mask } });
    let (status, _) = w.send("PATCH", &path, STRANGER, Some(body)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Such an address does not break the pages of the skills.
    let skills = format!("/api/companies/{}/skills", w.company);
    let (status, body) = w.send("GET", &skills, STRANGER, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Who may not, although they manage the company or hold the right.
#[tokio::test]
async fn folders_are_for_the_installations_administrators_and_agents_need_trust() {
    let w = World::new().await;
    let site = w.store.create_project(w.company, None, "Site", None).await;
    let other = w.store.create_project(w.company, None, "Other", None).await;
    let list = format!("/api/projects/{}/workspaces", site.unwrap().id);
    let other = format!("/api/projects/{}/workspaces", other.unwrap().id);
    w.exec(
        "UPDATE company_memberships SET membership_role = 'owner' \
         WHERE principal_type = 'user' AND membership_role = 'member'",
        &[],
    )
    .await;
    let owners: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM company_memberships WHERE membership_role = 'owner'",
    )
    .fetch_one(w.store.pool())
    .await
    .unwrap();
    assert_eq!(owners, 3);
    let here = json!({ "cwd": "/srv/site" });
    let (status, body) = w.send("POST", &list, STRANGER, Some(here.clone())).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let repo = json!({ "repoUrl": "https://host.test/a", "defaultRef": "-x" });
    let (status, _) = w.send("POST", &list, STRANGER, Some(repo)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, made) = w.send("POST", &list, ADMIN, Some(here.clone())).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let id = made["id"].as_str().unwrap();
    let name = json!({ "name": "x" });
    let astray = format!("{other}/{id}");
    let (status, _) = w.send("PATCH", &astray, ADMIN, Some(name.clone())).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // An import left none, or two, as the primary one.
    let path = format!("{list}/{id}");
    let (status, _) = w.send("POST", &list, ADMIN, Some(here.clone())).await;
    assert_eq!(status, StatusCode::CREATED);
    for sql in [
        "UPDATE project_workspaces SET is_primary = 0",
        "UPDATE project_workspaces SET is_primary = 1",
    ] {
        w.exec(sql, &[]).await;
        let (status, _) = w.send("PATCH", &path, STRANGER, Some(name.clone())).await;
        assert_eq!(status, StatusCode::OK);
        let (_, rows) = w.send("GET", &list, STRANGER, None).await;
        let primary = rows.as_array().unwrap().iter();
        assert_eq!(primary.filter(|row| row["isPrimary"] == true).count(), 1);
    }

    // Skills of a repository that is gone are not brought up to date.
    let repo = "https://github.com/team/app";
    let body = json!({ "repoUrl": repo, "defaultRef": "main" });
    let (status, body) = w.send("PATCH", &path, STRANGER, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    w.exec(
        "INSERT INTO project_skill_sources (id, company_id, project_id, workspace_id, \
         repository_url, tracking_ref, active, status, created_at) \
         SELECT 's', company_id, project_id, id, 'https://github.com/team/app', 'main', 1, \
         'ready', created_at FROM project_workspaces WHERE id = ?1",
        &[id],
    )
    .await;
    let active = async || -> i64 {
        sqlx::query_scalar("SELECT active FROM project_skill_sources")
            .fetch_one(w.store.pool())
            .await
            .unwrap()
    };
    let (_, _) = w.send("PATCH", &path, STRANGER, Some(name.clone())).await;
    assert_eq!(active().await, 1);
    let body = json!({ "repoUrl": "https://github.com/team/next" });
    let (status, _) = w.send("PATCH", &path, STRANGER, Some(body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(active().await, 0);

    // The right alone is not enough for an agent whose work is not trusted.
    w.exec(
        "INSERT INTO principal_permission_grants (id, company_id, principal_type, principal_id, \
         permission_key, created_at, updated_at) VALUES ('g', ?1, 'agent', ?2, 'tasks:assign', \
         ?3, ?3)",
        &[&w.company.to_string(), &w.agent.to_string(), STAMP],
    )
    .await;
    let (status, body) = w.send("PATCH", &path, AGENT, Some(name.clone())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let low = json!({ "authorizationPolicy": { "trustPreset": "low_trust_review" } });
    w.exec(
        "UPDATE agents SET permissions = ?1 WHERE id = ?2",
        &[&low.to_string(), &w.agent.to_string()],
    )
    .await;
    for (method, body) in [("PATCH", Some(name)), ("DELETE", None)] {
        let (status, _) = w.send(method, &path, AGENT, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    // An installation that only runs agents elsewhere takes no folders.
    let experimental = json!({ "enableManagedSandboxOnly": true });
    w.store.get_instance_settings().await.unwrap();
    w.exec(
        "UPDATE instance_settings SET experimental_json = ?1",
        &[&experimental.to_string()],
    )
    .await;
    let (status, _) = w.send("POST", &list, ADMIN, Some(here)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

/// Who may say what runs, and who may only start it.
#[cfg(unix)]
#[tokio::test]
async fn naming_a_command_takes_more_than_starting_it() {
    use paperclip_db::project_workspaces::{WorkspaceChange, WorkspacePlace};
    let w = World::new().await;
    w.plain_member().await;
    let site = w.store.create_project(w.company, None, "Site", None).await;
    let site = site.unwrap().id;
    let place = WorkspacePlace {
        company_id: w.company,
        project_id: site,
        may_name_folder: true,
    };
    let runtime = json!({ "jobs": [
        { "name": "a", "command": "echo $API_TOKEN $REGION", "env": {
            "API_TOKEN": "very-hidden", "REGION": "eu" } },
        { "name": "slow", "command": "touch began; sleep 60" },
        { "name": "fetch", "command": "git fetch $FROM", "env": {
            "FROM": "{{ workspace.repoUrl }}" } },
    ] });
    let config = json!({ "workspaceRuntime": runtime });
    let folder = work_folder();
    let new = WorkspaceChange {
        cwd: Some(Some(folder.to_string_lossy().into_owned())),
        setup_command: Some(Some("make".to_owned())),
        runtime_config: Some(config.as_object().cloned()),
        ..Default::default()
    };
    let made = w.store.create_project_workspace(place, &new).await.unwrap();
    let list = format!("/api/projects/{site}/workspaces");
    let base = format!("{list}/{}", made["id"].as_str().unwrap());
    let run = format!("{base}/runtime-commands/run");
    let first = json!({ "workspaceCommandId": "job:a" });
    let start = async |key: &str| w.send("POST", &run, key, Some(first.clone())).await;
    let (ok, forbidden) = (StatusCode::OK, StatusCode::FORBIDDEN);

    // Someone who may assign work, and nothing else.
    w.exec(
        "INSERT INTO principal_permission_grants (id, company_id, principal_type, principal_id, \
         permission_key, created_at, updated_at) SELECT 'p', ?1, 'user', id, 'tasks:assign', \
         ?2, ?2 FROM \"user\" WHERE email = 'plain@example.test'",
        &[&w.company.to_string(), STAMP],
    )
    .await;
    let other = json!({ "workspaceRuntime": { "jobs": [{ "name": "a", "command": "id" }] } });
    for body in [
        json!({ "runtimeConfig": other }),
        json!({ "runtimeConfig": null }),
        json!({ "setupCommand": "id" }),
        json!({ "cleanupCommand": "id" }),
        // One of the commands works with it.
        json!({ "repoUrl": "https://host.test/other" }),
    ] {
        let (status, told) = w.send("PATCH", &base, PLAIN, Some(body.clone())).await;
        assert_eq!(status, forbidden, "{body} {told}");
        let mut new = body.clone();
        new["repoUrl"] = json!("https://host.test/a");
        if new["runtimeConfig"].is_object() || new["setupCommand"].is_string() {
            let (status, told) = w.send("POST", &list, PLAIN, Some(new)).await;
            assert_eq!(status, forbidden, "{body} {told}");
        }
    }
    let body = json!({ "repoRef": "next" });
    let (status, told) = w.send("PATCH", &base, PLAIN, Some(body)).await;
    assert_eq!(status, ok, "{told}");
    // The page sends all of it back; only the name is new.
    let (_, rows) = w.send("GET", &list, PLAIN, None).await;
    let mut body = rows[0].clone();
    body["name"] = json!("Other");
    let (status, told) = w.send("PATCH", &base, PLAIN, Some(body)).await;
    assert_eq!(status, ok, "{told}");
    let (status, told) = start(PLAIN).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(told["operation"]["stdoutExcerpt"], "*** eu\n");
    assert!(!told.to_string().contains("very-hidden"), "{told}");

    // An agent through the one that reports to it, or as the CEO.
    assert_eq!(start(AGENT).await.0, forbidden);
    let (kind, empty) = (AdapterType::new("process").unwrap(), json!({}));
    let report = w.store.create_agent(
        w.company,
        "Report",
        AgentRole::Engineer,
        &kind,
        &empty,
        None,
        false,
    );
    let report = report.await.unwrap().id;
    w.exec(
        "UPDATE agents SET reports_to = ?1 WHERE id = ?2",
        &[&w.agent.to_string(), &report.to_string()],
    )
    .await;
    let task = w.task("Here", Some(site)).await;
    w.exec(
        "UPDATE issues SET assignee_agent_id = ?1, status = 'todo' WHERE id = ?2",
        &[&report.to_string(), &task.to_string()],
    )
    .await;
    assert_eq!(start(AGENT).await.0, ok);
    w.run("DELETE FROM issues WHERE id = ?", task).await;
    assert_eq!(start(AGENT).await.0, forbidden);
    w.run("UPDATE agents SET role = 'ceo' WHERE id = ?", w.agent)
        .await;
    assert_eq!(start(AGENT).await.0, ok);
    let low = json!({ "authorizationPolicy": { "trustPreset": "low_trust_review" } });
    w.exec(
        "UPDATE agents SET permissions = ?1 WHERE id = ?2",
        &[&low.to_string(), &w.agent.to_string()],
    )
    .await;
    assert_eq!(start(AGENT).await.0, forbidden);

    // When the server stops, so does the job, and says so.
    let config = Config::from_getter(|_| None).unwrap();
    let state = AppState::new(w.store.clone(), config);
    let (stop, jobs) = (state.shutdown.clone(), state.workspace_jobs.clone());
    let w = World {
        router: app(state),
        ..w
    };
    let body = json!({ "workspaceCommandId": "job:slow" });
    let slow = w.send("POST", &run, STRANGER, Some(body));
    let stopped = async {
        while !folder.join("began").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        stop.cancel();
    };
    let limit = std::time::Duration::from_secs(30);
    let both = async { tokio::join!(slow, stopped) };
    let ((status, told), ()) = tokio::time::timeout(limit, both).await.unwrap();
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{told}");
    assert!(
        told["error"]
            .as_str()
            .unwrap()
            .contains("stopped before it ended"),
        "{told}"
    );
    jobs.close();
    tokio::time::timeout(limit, jobs.wait()).await.unwrap();

    // An installation that only runs agents elsewhere runs no jobs.
    let experimental = json!({ "enableManagedSandboxOnly": true });
    w.store
        .set_instance_experimental(&experimental)
        .await
        .unwrap();
    let (status, _) = w.send("POST", &run, STRANGER, Some(first)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

/// Secrets and vaults by their own address: the company is that of the row.
#[tokio::test]
async fn secrets_are_reached_without_naming_their_company() {
    let w = World::with_secrets().await;
    // Someone of another company.
    const FAR: &str = "privacy-far-key";
    let other = w.store.create_company("Other", "OTH").await.unwrap().id;
    let far = w.store.create_user(FAR, "far@example.test", None).await;
    let far = far.unwrap().id;
    let named = far.to_string();
    let joined = w
        .store
        .ensure_membership(other, "user", &named, Some("owner"));
    joined.await.unwrap();
    let hash = hash_agent_key(FAR);
    let key = w
        .store
        .create_board_key(far, None, FAR, &hash, None, None, None);
    key.await.unwrap();

    let base = format!("/api/companies/{}", w.company);
    let body = json!({ "name": "PLACE", "value": "one" });
    let (status, made) = w
        .send("POST", &format!("{base}/secrets"), ADMIN, Some(body))
        .await;
    assert!(status.is_success(), "{made}");
    let secret = format!("/api/secrets/{}", made["id"].as_str().unwrap());
    let body = json!({ "provider": "local_encrypted", "displayName": "Vault", "config": {} });
    let vaults = format!("{base}/secret-provider-configs");
    let (status, made) = w.send("POST", &vaults, ADMIN, Some(body)).await;
    assert!(status.is_success(), "{made}");
    let vault = format!(
        "/api/secret-provider-configs/{}",
        made["id"].as_str().unwrap()
    );
    let calls = |secret: &str, vault: &str| {
        [
            ("GET", vault.to_owned(), None),
            (
                "PATCH",
                vault.to_owned(),
                Some(json!({ "displayName": "New" })),
            ),
            ("POST", format!("{vault}/default"), None),
            ("POST", format!("{vault}/health"), None),
            ("GET", format!("{secret}/usage"), None),
            (
                "PATCH",
                secret.to_owned(),
                Some(json!({ "description": "Where" })),
            ),
            (
                "POST",
                format!("{secret}/rotate"),
                Some(json!({ "value": "two", "providerConfigId": null })),
            ),
            ("DELETE", secret.to_owned(), None),
            ("DELETE", vault.to_owned(), None),
        ]
    };
    // To others a row is missing, exactly like one that never was.
    let never = Uuid::now_v7();
    let none = calls(
        &format!("/api/secrets/{never}"),
        &format!("/api/secret-provider-configs/{never}"),
    );
    for ((method, path, body), (_, missing, _)) in calls(&secret, &vault).into_iter().zip(none) {
        let told = w.send(method, &path, FAR, body.clone()).await;
        assert_eq!(told.0, StatusCode::NOT_FOUND, "{method} {path} {}", told.1);
        let absent = w.send(method, &missing, ADMIN, body.clone()).await;
        assert_eq!(told, absent, "{method} {path}");
        let (status, _) = w.send(method, &path, AGENT, body.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
        if method != "GET" {
            let (status, _) = w.send(method, &path, VIEWER, body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
        }
    }
    for (method, path, body) in calls("/api/secrets/no", "/api/secret-provider-configs/no") {
        let (status, _) = w.send(method, &path, ADMIN, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
    }
    // A personal one is not known here, not even to its owner.
    let own = json!({ "name": "MINE", "value": "own", "scope": "user" });
    let (status, own) = w
        .send("POST", &format!("{base}/secrets"), STRANGER, Some(own))
        .await;
    assert!(status.is_success(), "{own}");
    let row = async || -> (String, String, i64) {
        sqlx::query_as("SELECT ciphertext, updated_at, version FROM company_secrets WHERE id = ?")
            .bind(own["id"].as_str().unwrap().to_owned())
            .fetch_one(w.store.pool())
            .await
            .unwrap()
    };
    let before = row().await;
    let mine = format!("/api/secrets/{}", own["id"].as_str().unwrap());
    for (method, path, body) in calls(&mine, "/none") {
        if path.starts_with(&mine) {
            let (status, _) = w.send(method, &path, STRANGER, body).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
        }
    }
    assert_eq!(row().await, before);
    // Where it is used, by name for those who may know it.
    let hidden = w.private_project().await;
    for (kind, id) in [
        ("agent", w.agent.to_string()),
        ("project", hidden.to_string()),
        ("plugin", "tool".to_owned()),
    ] {
        w.exec(
            "INSERT INTO company_secret_bindings (id, company_id, secret_id, target_type, \
             target_id, config_path, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, 'env.PLACE', ?6, ?6)",
            &[
                &Uuid::now_v7().to_string(),
                &w.company.to_string(),
                secret.rsplit('/').next().unwrap(),
                kind,
                &id,
                STAMP,
            ],
        )
        .await;
    }
    for (key, project) in [(ADMIN, "Vault".to_owned()), (STRANGER, hidden.to_string())] {
        let (status, body) = w.send("GET", &format!("{secret}/usage"), key, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let label = |kind: &str| {
            let mut all = body["bindings"].as_array().unwrap().iter();
            let found = all.find(|row| row["targetType"] == kind).unwrap();
            found["target"]["label"].as_str().unwrap().to_owned()
        };
        assert_eq!(label("agent"), "Worker");
        assert_eq!(label("project"), project);
        assert_eq!(label("plugin"), "tool");
    }
    // The vault goes with the new value, and has to be one of the company.
    let rotate = format!("{secret}/rotate");
    let body = json!({ "value": "next", "providerConfigId": never });
    let (status, _) = w.send("POST", &rotate, ADMIN, Some(body)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let body = json!({ "value": "next", "providerConfigId": vault.rsplit('/').next() });
    let (status, told) = w.send("POST", &rotate, ADMIN, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{told}");
    assert_eq!(told["latestVersion"], 2);
    assert_eq!(told["providerConfigId"], json!(vault.rsplit('/').next()));
    let mut said = Vec::new();
    for (method, path, body) in calls(&secret, &vault) {
        let (status, body) = w.send(method, &path, ADMIN, body).await;
        assert_eq!(status, StatusCode::OK, "{method} {path} {body}");
        said.push(body);
    }
    assert_eq!(said[1]["displayName"], "New");
    assert_eq!(said[2]["isDefault"], true);
    assert_eq!(said[6]["providerConfigId"], Value::Null);
    assert_eq!(said[5]["description"], "Where");
    assert_eq!(said[7], json!({ "ok": true }));
    let (status, _) = w.send("DELETE", &secret, ADMIN, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A secret goes with the settings that use it, for those who may change
/// all of them.
#[tokio::test]
async fn a_deleted_secret_leaves_the_settings_that_used_it() {
    let w = World::with_secrets().await;
    w.plain_member().await;
    let all = format!("/api/companies/{}/secrets", w.company);
    let make = async |name: &str| -> String {
        let body = json!({ "name": name, "value": "words" });
        let (status, made) = w.send("POST", &all, ADMIN, Some(body)).await;
        assert!(status.is_success(), "{made}");
        made["id"].as_str().unwrap().to_owned()
    };
    let bind = async |secret: &str, kind: &str, target: &str, path: &str| {
        w.exec(
            "INSERT INTO company_secret_bindings (id, company_id, secret_id, target_type, \
             target_id, config_path, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
            &[
                &Uuid::now_v7().to_string(),
                &w.company.to_string(),
                secret,
                kind,
                target,
                path,
                STAMP,
            ],
        )
        .await;
    };
    let delete = async |key: &str, secret: &str| {
        let path = format!("/api/secrets/{secret}");
        w.send("DELETE", &path, key, None).await
    };
    let (ok, forbidden) = (StatusCode::OK, StatusCode::FORBIDDEN);
    let agent = w.agent.to_string();
    let site = w.store.create_project(w.company, None, "Site", None).await;
    let site = site.unwrap().id.to_string();
    let vault = w.private_project().await.to_string();
    let routines = format!("/api/companies/{}/routines", w.company);
    let body = json!({ "title": "Daily", "assigneeAgentId": agent });
    let (status, made) = w.send("POST", &routines, STRANGER, Some(body)).await;
    assert!(status.is_success(), "{made}");
    let routine = made["id"].as_str().unwrap().to_owned();

    // Used by an agent, a project and a routine; one variable has another
    // value by now.
    let one = make("ONE").await;
    let env = json!({
        "KEY": { "type": "secret_ref", "secretId": one },
        "OLD": { "type": "plain", "value": "x" },
        "STAYS": { "type": "plain", "value": "y" },
    });
    let left = json!({ "OLD": env["OLD"], "STAYS": env["STAYS"] });
    let config = json!({ "command": "true", "env": env });
    w.exec(
        "UPDATE agents SET adapter_config = ?1 WHERE id = ?2",
        &[&config.to_string(), &agent],
    )
    .await;
    for (sql, id) in [
        ("UPDATE projects SET env = ?1 WHERE id = ?2", &site),
        ("UPDATE routines SET env = ?1 WHERE id = ?2", &routine),
    ] {
        w.exec(sql, &[&env.to_string(), id]).await;
    }
    for (kind, id) in [("agent", &agent), ("project", &site), ("routine", &routine)] {
        bind(&one, kind, id, "env.KEY").await;
    }
    bind(&one, "agent", &agent, "env.OLD").await;
    let revisions = async || -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM routine_revisions")
            .fetch_one(w.store.pool())
            .await
            .unwrap()
    };
    let before = revisions().await;
    // It takes the right to change the agent.
    let (status, body) = delete(PLAIN, &one).await;
    assert_eq!(status, forbidden, "{body}");
    let saved = async |sql: &'static str, id: &str| -> Value {
        let text: String = sqlx::query_scalar(sql)
            .bind(id.to_owned())
            .fetch_one(w.store.pool())
            .await
            .unwrap();
        serde_json::from_str(&text).unwrap()
    };
    let agents = "SELECT adapter_config FROM agents WHERE id = ?";
    assert_eq!(saved(agents, &agent).await, config);
    let (status, body) = delete(STRANGER, &one).await;
    assert_eq!((status, body), (ok, json!({ "ok": true })));
    assert_eq!(saved(agents, &agent).await["env"], left);
    let projects = "SELECT env FROM projects WHERE id = ?";
    assert_eq!(saved(projects, &site).await, left);
    let of_routine = "SELECT env FROM routines WHERE id = ?";
    assert_eq!(saved(of_routine, &routine).await, left);
    assert_eq!(revisions().await, before + 1);

    // Not where the caller may not look, nor what is there for everyone.
    let two = make("TWO").await;
    bind(&two, "project", &vault, "env.KEY").await;
    let three = make("THREE").await;
    bind(
        &three,
        "environment",
        &Uuid::now_v7().to_string(),
        "env.KEY",
    )
    .await;
    for secret in [&two, &three] {
        let (status, body) = delete(STRANGER, secret).await;
        assert_eq!(status, forbidden, "{body}");
        assert_eq!(delete(ADMIN, secret).await.0, ok);
    }

    // What signs a connection in stays, and stays in use.
    let four = make("FOUR").await;
    let refs = json!([{ "secretId": four, "configPath": "token" }]);
    w.exec(
        "INSERT INTO tool_applications (id, company_id, name, type, created_at, updated_at) \
         VALUES ('a', ?1, 'App', 'mcp_http', ?2, ?2)",
        &[&w.company.to_string(), STAMP],
    )
    .await;
    w.exec(
        "INSERT INTO tool_connections (id, company_id, application_id, name, uid, transport, \
         credential_secret_refs, created_at, updated_at) \
         VALUES ('c', ?1, 'a', 'Mail', 'mail', 'mcp_remote', ?2, ?3, ?3)",
        &[&w.company.to_string(), &refs.to_string(), STAMP],
    )
    .await;
    let (status, body) = delete(ADMIN, &four).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "secret_used_by_connection");
    let path = format!("/api/secrets/{four}");
    for (status, answer) in [
        ("disabled", StatusCode::CONFLICT),
        ("deleted", StatusCode::UNPROCESSABLE_ENTITY),
        ("active", ok),
    ] {
        let body = json!({ "status": status });
        let (told, body) = w.send("PATCH", &path, ADMIN, Some(body)).await;
        assert_eq!(told, answer, "{status} {body}");
    }

    // One that is switched off gets no new value.
    let five = make("FIVE").await;
    let path = format!("/api/secrets/{five}");
    let body = json!({ "status": "disabled" });
    assert_eq!(w.send("PATCH", &path, ADMIN, Some(body)).await.0, ok);
    let body = json!({ "value": "new" });
    let (status, _) = w
        .send("POST", &format!("{path}/rotate"), ADMIN, Some(body))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

/// What else a deletion reaches: environments, private projects, open
/// proposals, and imports from before.
#[tokio::test]
async fn deleting_a_secret_reaches_every_place_that_names_it() {
    let w = World::with_secrets().await;
    let company = w.company.to_string();
    let agent = w.agent.to_string();
    let secrets = format!("/api/companies/{company}/secrets");
    let saved = async |sql: &'static str, id: &str| -> Value {
        let text: String = sqlx::query_scalar(sql)
            .bind(id.to_owned())
            .fetch_one(w.store.pool())
            .await
            .unwrap();
        serde_json::from_str(&text).unwrap()
    };
    let bind = async |secret: &str, kind: &str, target: &str, path: &str| {
        w.exec(
            "INSERT INTO company_secret_bindings (id, company_id, secret_id, target_type, \
             target_id, config_path, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
            &[
                &Uuid::now_v7().to_string(),
                &company,
                secret,
                kind,
                target,
                path,
                STAMP,
            ],
        )
        .await;
    };
    let one = w.secret("ONE", "words").await;
    let named = json!({ "type": "secret_ref", "secretId": one });
    let env = json!({ "KEY": named, "STAYS": { "type": "plain", "value": "y" } });
    let left = json!({ "STAYS": env["STAYS"] });

    // An environment has no binding for what it names.
    let place = Uuid::now_v7().to_string();
    let twice = json!({ "KEY": named, "SAME": named, "STAYS": env["STAYS"] });
    w.exec(
        "INSERT INTO environments (id, name, env_vars_json, created_at, updated_at) \
         VALUES (?1, 'Shared box', ?2, ?3, ?3)",
        &[&place, &twice.to_string(), STAMP],
    )
    .await;
    let vault = w.private_project().await.to_string();
    let sql = "UPDATE projects SET env = ?1 WHERE id = ?2";
    w.exec(sql, &[&env.to_string(), &vault]).await;
    bind(&one, "project", &vault, "env.KEY").await;
    // An import used to save the name of the variable alone.
    let config = json!({ "command": "true", "env": env });
    let sql = "UPDATE agents SET adapter_config = ?1 WHERE id = ?2";
    w.exec(sql, &[&config.to_string(), &agent]).await;
    bind(&one, "agent", &agent, "KEY").await;
    let body = json!({ "title": "Daily", "assigneeAgentId": agent });
    let routines = format!("/api/companies/{company}/routines");
    let (status, made) = w.send("POST", &routines, ADMIN, Some(body)).await;
    assert!(status.is_success(), "{made}");
    let routine = made["id"].as_str().unwrap().to_owned();
    let sql = "UPDATE routines SET env = ?1 WHERE id = ?2";
    w.exec(sql, &[&env.to_string(), &routine]).await;
    bind(&one, "routine", &routine, "env.KEY").await;

    // They are all listed by name.
    let path = format!("{secrets}/{one}/usage");
    let (status, usage) = w.send("GET", &path, ADMIN, None).await;
    assert_eq!(status, StatusCode::OK, "{usage}");
    let mut labels: Vec<_> = usage["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let label = row["target"]["label"].as_str().unwrap();
            (row["targetType"].as_str().unwrap(), label)
        })
        .filter(|(kind, _)| *kind != "agent")
        .collect();
    labels.sort_unstable();
    let expected = [
        ("environment", "Shared box"),
        ("environment", "Shared box"),
        ("project", "Vault"),
        ("routine", "Daily"),
    ];
    assert_eq!(labels, expected);

    // A proposal to use it is turned down.
    let run = Uuid::now_v7().to_string();
    w.exec(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?4)",
        &[&run, &company, &agent, STAMP],
    )
    .await;
    w.exec(
        "INSERT INTO company_secret_proposals (id, company_id, kind, justification, secret_id, \
         target_type, target_id, config_path, proposed_by_agent_id, origin_run_id, expires_at, \
         created_at, updated_at) \
         VALUES (?1, ?2, 'binding', 'why', ?3, 'agent', ?4, 'env.KEY', ?4, ?5, ?6, ?6, ?6)",
        &[
            &Uuid::now_v7().to_string(),
            &company,
            &one,
            &agent,
            &run,
            STAMP,
        ],
    )
    .await;

    // Nothing happens when it is used where the caller was not asked about.
    let by = paperclip_db::IssueCreator::default();
    let id: Uuid = one.parse().unwrap();
    let raced = w.store.remove_company_secret(w.company, id, &[], &by).await;
    let changed = paperclip_db::secret_removal::SecretRemovalError::Changed;
    assert_eq!(raced.unwrap_err().to_string(), changed.to_string());
    let agents = "SELECT adapter_config FROM agents WHERE id = ?";
    assert_eq!(saved(agents, &agent).await, config);

    // Someone who may not change the environment does not delete it.
    let path = format!("{secrets}/{one}");
    let (status, body) = w.send("DELETE", &path, STRANGER, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = w.send("DELETE", &path, ADMIN, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let places = "SELECT env_vars_json FROM environments WHERE id = ?";
    assert_eq!(saved(places, &place).await, left);
    let projects = "SELECT env FROM projects WHERE id = ?";
    assert_eq!(saved(projects, &vault).await, left);
    assert_eq!(saved(agents, &agent).await["env"], left);
    let newest = "SELECT snapshot FROM routine_revisions WHERE routine_id = ? \
                  ORDER BY revision_number DESC LIMIT 1";
    let newest = saved(newest, &routine).await.to_string();
    assert!(
        newest.contains("STAYS") && !newest.contains("KEY"),
        "{newest}"
    );
    let turned_down: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM activity_log WHERE action = 'secret.proposal.rejected'",
    )
    .fetch_one(w.store.pool())
    .await
    .unwrap();
    assert_eq!(turned_down, 1);
    // The agent can be saved again.
    let path = format!("/api/agents/{agent}");
    let (status, body) = w
        .send(
            "PATCH",
            &path,
            ADMIN,
            Some(json!({ "adapterConfig": { "env": left } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A routine is changed by who may assign work, an environment by the
    // administrators of the installation.
    w.plain_member().await;
    let daily = w.secret("DAILY", "words").await;
    bind(&daily, "routine", &routine, "env.OTHER").await;
    let shared = w.secret("SHARED", "words").await;
    let env = json!({ "KEY": { "type": "secret_ref", "secretId": shared } });
    let sql = "UPDATE environments SET env_vars_json = ?1 WHERE id = ?2";
    w.exec(sql, &[&env.to_string(), &place]).await;
    for (secret, no, yes) in [(&daily, PLAIN, STRANGER), (&shared, STRANGER, ADMIN)] {
        let path = format!("{secrets}/{secret}");
        let (status, body) = w.send("DELETE", &path, no, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) = w.send("DELETE", &path, yes, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }

    // An agent whose instructions are kept elsewhere is not changed by a
    // member.
    let two = w.secret("TWO", "words").await;
    let named = json!({ "type": "secret_ref", "secretId": two });
    let config = json!({ "instructionsBundleMode": "external", "env": { "KEY": named } });
    let sql = "UPDATE agents SET adapter_config = ?1 WHERE id = ?2";
    w.exec(sql, &[&config.to_string(), &agent]).await;
    bind(&two, "agent", &agent, "env.KEY").await;
    let path = format!("{secrets}/{two}");
    let (status, body) = w.send("DELETE", &path, STRANGER, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(saved(agents, &agent).await, config);
}

/// What an account or a channel signs in with stays while that is there.
#[tokio::test]
async fn a_saved_sign_in_is_neither_deleted_nor_switched_off() {
    let w = World::with_secrets().await;
    let company = w.company.to_string();
    let conflict = StatusCode::CONFLICT;
    w.exec(
        "INSERT INTO tool_applications (id, company_id, name, type, created_at, updated_at) \
         VALUES ('a', ?1, 'App', 'mcp_http', ?2, ?2)",
        &[&company, STAMP],
    )
    .await;
    w.exec(
        "INSERT INTO tool_connections (id, company_id, application_id, name, uid, transport, \
         created_at, updated_at) VALUES ('c', ?1, 'a', 'Mail', 'mail', 'mcp_remote', ?2, ?2)",
        &[&company, STAMP],
    )
    .await;
    let grant = async |id: &str, secret: &str| {
        let refs = json!([{ "secretId": secret, "configPath": "token" }]).to_string();
        w.exec(
            "INSERT INTO connection_grants (id, company_id, connection_id, kind, \
             subject_user_id, credential_secret_refs, created_at, updated_at) \
             VALUES (?1, ?2, 'c', 'user', ?1, ?3, ?4, ?4)",
            &[id, &company, &refs, STAMP],
        )
        .await;
    };
    let refused = async |method: &str, path: &str, key: &str, body: Option<Value>| {
        let (status, body) = w.send(method, path, key, body).await;
        assert_eq!(status, conflict, "{method} {path} {body}");
        assert_eq!(body["code"], "secret_used_by_connection", "{path}");
    };
    let off = || Some(json!({ "status": "disabled" }));

    let granted = w.secret("granted", "words").await;
    grant("g1", &granted).await;
    // The server names this one itself.
    let client = w.secret("client", "words").await;
    let sql = "UPDATE company_secrets SET name = ?1 WHERE id = ?2";
    w.exec(sql, &["tool_oauth:c:oauth.client_secret", &client])
        .await;
    let signing = w.secret("signing", "words").await;
    w.exec(
        "INSERT INTO chat_endpoints (id, company_id, connection_id, provider, public_id, \
         assigned_agent_id, signing_secret_id, capabilities, created_at, updated_at) \
         VALUES ('e', ?1, 'c', 'slack', 'p', ?2, ?3, '{}', ?4, ?4)",
        &[&company, &w.agent.to_string(), &signing, STAMP],
    )
    .await;
    for secret in [&granted, &client, &signing] {
        let path = format!("/api/companies/{company}/secrets/{secret}");
        refused("DELETE", &path, ADMIN, None).await;
        refused("PATCH", &path, ADMIN, off()).await;
    }

    let path = format!("/api/companies/{company}/secrets/{client}");
    let renamed = Some(json!({ "name": "old" }));
    refused("PATCH", &path, ADMIN, renamed).await;

    // One's own as well, and what it is defined by.
    w.own_secret(STRANGER, "mine", "words").await;
    let mine: (String, String) = sqlx::query_as(
        "SELECT id, user_secret_definition_id FROM company_secrets WHERE scope = 'user'",
    )
    .fetch_one(w.store.pool())
    .await
    .unwrap();
    grant("g2", &mine.0).await;
    let own = format!("/api/companies/{company}/me/user-secrets/{}", mine.0);
    let defined = format!(
        "/api/companies/{company}/user-secret-definitions/{}",
        mine.1
    );
    for (path, key) in [(&own, STRANGER), (&defined, ADMIN)] {
        refused("DELETE", path, key, None).await;
        refused("PATCH", path, key, off()).await;
        refused("PATCH", path, key, Some(json!({ "status": "deleted" }))).await;
    }

    // Until the account is disconnected and the channel is gone.
    w.exec("UPDATE connection_grants SET status = 'revoked'", &[])
        .await;
    w.exec("UPDATE tool_connections SET status = 'archived'", &[])
        .await;
    w.exec("UPDATE chat_endpoints SET status = 'archived'", &[])
        .await;
    for secret in [&granted, &client, &signing] {
        let path = format!("/api/companies/{company}/secrets/{secret}");
        let (status, body) = w.send("DELETE", &path, ADMIN, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }
    let (status, body) = w.send("DELETE", &own, STRANGER, None).await;
    assert!(status.is_success(), "{body}");
}

/// A service from its first start to its last stop, over a restart of the
/// server.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn services_of_a_workspace_run_until_they_are_stopped() {
    use paperclip_db::project_workspaces::{WorkspaceChange, WorkspacePlace};
    use paperclip_server::services::workspace_services::find_again;
    // Says in the output why the server could not do something.
    let told = tracing_subscriber::fmt().with_test_writer().finish();
    let _told = tracing::subscriber::set_default(told);
    let folder = work_folder();
    let home = folder.join("home");
    // A server that knows nothing but what is saved.
    let server = |store: &Store| {
        let config = Config::from_getter(|key| {
            (key == "PAPERCLIP_HOME").then(|| home.to_string_lossy().into_owned())
        });
        app(AppState::new(store.clone(), config.unwrap()))
    };
    let w = World::new().await;
    let w = World {
        router: server(&w.store),
        ..w
    };
    let site = w.store.create_project(w.company, None, "Site", None).await;
    let site = site.unwrap().id;
    let place = WorkspacePlace {
        company_id: w.company,
        project_id: site,
        may_name_folder: true,
    };
    let runtime = json!({ "commands": [
        {
            "name": "web", "kind": "service", "port": { "type": "auto" },
            "command": "echo $API_TOKEN; exec timeout 120 python3 -m http.server $PORT --bind 127.0.0.1",
            "env": { "API_TOKEN": "very-hidden" },
            "readiness": { "type": "http", "urlTemplate": "http://127.0.0.1:{{port}}/" },
        },
        { "name": "job", "kind": "job", "command": "true" },
        { "name": "idle", "kind": "service", "command": "exec sleep 120" },
        { "name": "off", "kind": "service", "command": "x", "disabledReason": "Not here" },
    ] });
    let store = w.store.clone();
    let workspace = async |runtime: Value, shared: Option<&str>| -> (String, Uuid) {
        let config = json!({ "workspaceRuntime": runtime });
        let new = WorkspaceChange {
            cwd: Some(Some(folder.to_string_lossy().into_owned())),
            shared_workspace_key: shared.map(|key| Some(key.to_owned())),
            runtime_config: Some(config.as_object().cloned()),
            ..Default::default()
        };
        let made = store.create_project_workspace(place, &new).await.unwrap();
        let id: Uuid = made["id"].as_str().unwrap().parse().unwrap();
        (format!("/api/projects/{site}/workspaces/{id}"), id)
    };
    let (base, _) = workspace(runtime, None).await;
    let act = async |w: &World, base: &str, action: &str, key: &str, body: Value| {
        let path = format!("{base}/runtime-services/{action}");
        w.send("POST", &path, key, Some(body)).await
    };
    let (ok, invalid) = (StatusCode::OK, StatusCode::UNPROCESSABLE_ENTITY);
    let found = |told: &Value, name: &str| -> Value {
        let rows = told["workspace"]["runtimeServices"].as_array().unwrap();
        let row = rows.iter().find(|row| row["serviceName"] == name);
        row.unwrap_or(&Value::Null).clone()
    };

    let (status, _) = act(&w, &base, "start", VIEWER, json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, told) = act(&w, &base, "start", STRANGER, json!({})).await;
    assert_eq!(status, ok, "{told}");
    assert!(!told.to_string().contains("very-hidden"), "{told}");
    assert_eq!(told["operation"]["status"], "succeeded");
    let (web, idle) = (found(&told, "web"), found(&told, "idle"));
    assert_eq!(web["status"], "running");
    assert_eq!(web["healthStatus"], "healthy");
    assert_eq!(idle["status"], "running");
    assert_eq!(found(&told, "off"), Value::Null);
    let port = web["port"].as_i64().unwrap();
    assert_eq!(web["url"], format!("http://127.0.0.1:{port}/"));
    let config = &told["workspace"]["runtimeConfig"];
    assert_eq!(config["desiredState"], "running");
    let states = json!({ "0": "running", "1": "running", "2": "stopped" });
    assert_eq!(config["serviceStates"], states);
    // What runs already stays.
    let (status, told) = act(&w, &base, "start", STRANGER, json!({})).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(found(&told, "web")["providerRef"], web["providerRef"]);
    // Nor is the workspace taken away under them.
    let (status, told) = w.send("DELETE", &base, ADMIN, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{told}");

    // Another server finds them, and can stop what it did not start.
    let w = World {
        router: server(&w.store),
        ..w
    };
    find_again(&w.store).await.unwrap();
    let named = json!({ "workspaceCommandId": "service:web" });
    let (status, told) = act(&w, &base, "restart", STRANGER, named).await;
    assert_eq!(status, ok, "{told}");
    let again = found(&told, "web");
    assert_eq!((&again["id"], &again["port"]), (&web["id"], &web["port"]));
    assert_ne!(again["providerRef"], web["providerRef"]);
    assert_eq!(found(&told, "idle")["providerRef"], idle["providerRef"]);
    let named = json!({ "runtimeServiceId": idle["id"] });
    let (status, told) = act(&w, &base, "stop", STRANGER, named).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(found(&told, "idle")["status"], "stopped");
    assert_eq!(found(&told, "web")["status"], "running");
    let states = json!({ "0": "running", "1": "stopped", "2": "stopped" });
    assert_eq!(told["workspace"]["runtimeConfig"]["serviceStates"], states);

    // One that ends by itself is seen to.
    let pid = again["providerRef"].as_str().unwrap();
    let kill = ["-KILL", "--", &format!("-{pid}")].map(str::to_owned);
    let killed = std::process::Command::new("kill").args(kill).status();
    assert!(killed.unwrap().success());
    let state = async || -> String {
        sqlx::query_scalar("SELECT status FROM workspace_runtime_services WHERE id = ?")
            .bind(web["id"].as_str().unwrap().to_owned())
            .fetch_one(w.store.pool())
            .await
            .unwrap()
    };
    for _ in 0..200 {
        if state().await != "running" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(state().await, "failed");
    let (status, told) = act(&w, &base, "start", STRANGER, json!({ "serviceIndex": 0 })).await;
    assert_eq!(status, ok, "{told}");

    // What cannot be done is said.
    for (action, body, expected, why) in [
        (
            "start",
            json!({ "serviceIndex": 9 }),
            invalid,
            "not defined",
        ),
        ("start", json!({ "serviceIndex": 2 }), invalid, "Not here"),
        (
            "run",
            json!({ "workspaceCommandId": "service:web" }),
            invalid,
            "not run",
        ),
        (
            "stop",
            json!({ "workspaceCommandId": "job:job" }),
            invalid,
            "only be run",
        ),
        (
            "stop",
            json!({ "runtimeServiceId": Uuid::new_v4() }),
            StatusCode::NOT_FOUND,
            "not found",
        ),
    ] {
        let (status, told) = act(&w, &base, action, STRANGER, body).await;
        assert_eq!(status, expected, "{told}");
        assert!(told["error"].as_str().unwrap().contains(why), "{told}");
    }
    let (status, told) = act(&w, &base, "stop", STRANGER, json!({})).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(found(&told, "web")["status"], "stopped");
    assert_eq!(
        told["workspace"]["runtimeConfig"]["desiredState"],
        "stopped"
    );
    let (status, told) = w.send("DELETE", &base, ADMIN, None).await;
    assert_eq!(status, ok, "{told}");

    // One that does not come up says why, without its secrets.
    let busy = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = busy.local_addr().unwrap().port();
    let silent = json!({ "type": "http", "urlTemplate": format!("http://127.0.0.1:{port}/?token=very-hidden"),
        "timeoutSec": 1 });
    let runtime = json!({ "services": [
        { "name": "bad", "command": "echo $API_TOKEN broken; exit 3",
          "env": { "API_TOKEN": "very-hidden" } },
        { "name": "taken", "command": "sleep 60", "port": port },
        { "name": "silent", "command": "exec sleep 60", "readiness": silent },
        { "name": "odd", "command": "sleep 60", "lifecycle": "forever" },
    ] });
    let (base, id) = workspace(runtime, Some("team")).await;
    for (index, why) in [
        (0, vec!["exit code 3", "*** broken"]),
        (1, vec!["is in use"]),
        (2, vec!["was not ready after 1 seconds"]),
        (3, vec!["lifecycle"]),
    ] {
        let body = json!({ "serviceIndex": index });
        let (status, told) = act(&w, &base, "start", STRANGER, body).await;
        assert_eq!(status, invalid, "{told}");
        assert_eq!(told["code"], "workspace_service_failed", "{told}");
        let said = told["error"].as_str().unwrap();
        assert!(why.iter().all(|why| said.contains(why)), "{said}");
        assert!(!told.to_string().contains("very-hidden"), "{told}");
    }
    let left = w.store.workspace_services(w.company, id).await.unwrap();
    assert!(left.iter().all(|service| !service.live), "{left:?}");

    // An agent does not stop what a project shares; it may start it.
    w.run("UPDATE agents SET role = 'ceo' WHERE id = ?", w.agent)
        .await;
    for action in ["stop", "restart"] {
        let (status, told) = act(&w, &base, action, AGENT, json!({})).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{told}");
    }
    w.exec(
        "INSERT INTO principal_permission_grants (id, company_id, principal_type, principal_id, \
         permission_key, created_at, updated_at) VALUES ('g', ?1, 'agent', ?2, 'tasks:assign', \
         ?3, ?3)",
        &[&w.company.to_string(), &w.agent.to_string(), STAMP],
    )
    .await;
    let moved = json!({ "cwd": null, "repoUrl": "https://host.test/a" });
    for (body, why) in [
        (json!({ "sharedWorkspaceKey": null }), "shared under"),
        (moved.clone(), "that is shared"),
    ] {
        let (status, told) = w.send("PATCH", &base, AGENT, Some(body)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{told}");
        assert!(told["error"].as_str().unwrap().contains(why), "{told}");
    }
    let set = async |service: Value| {
        let config = json!({ "workspaceRuntime": { "services": [service] } });
        let body = json!({ "runtimeConfig": config });
        let (status, told) = w.send("PATCH", &base, STRANGER, Some(body)).await;
        assert_eq!(status, ok, "{told}");
    };
    // One that fails is not kept alive by what it left behind.
    let crash = "setsid sleep 120 & sleep 3; exit 3";
    set(json!({ "name": "crash", "command": crash })).await;
    let (status, told) = act(&w, &base, "start", STRANGER, json!({})).await;
    assert_eq!(status, ok, "{told}");
    for _ in 0..400 {
        let known = w.store.workspace_services(w.company, id).await.unwrap();
        if known.iter().all(|service| !service.live) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let known = w.store.workspace_services(w.company, id).await.unwrap();
    assert!(known.iter().all(|service| !service.live), "{known:?}");
    let pid = |told: &Value| found(told, "idle")["providerRef"].clone();
    set(json!({ "name": "idle", "command": "exec sleep 120" })).await;
    let (status, told) = act(&w, &base, "start", AGENT, json!({})).await;
    assert_eq!(status, ok, "{told}");
    let first = pid(&told);
    // Nor does it take it away by starting it anew. What cannot start leaves
    // the one that runs alone.
    set(json!({ "name": "idle", "command": "exec sleep 120", "port": port })).await;
    for (key, why) in [(AGENT, "does not replace"), (STRANGER, "is in use")] {
        let (status, told) = act(&w, &base, "start", key, json!({})).await;
        assert_eq!(status, invalid, "{told}");
        assert!(told["error"].as_str().unwrap().contains(why), "{told}");
    }
    let known = w.store.workspace_services(w.company, id).await.unwrap();
    assert!(known.iter().any(|service| service.live), "{known:?}");
    set(json!({ "name": "idle", "command": "exec sleep 121" })).await;
    let (status, told) = act(&w, &base, "start", STRANGER, json!({})).await;
    assert_eq!(status, ok, "{told}");
    assert_ne!(pid(&told), first);
    assert!(!std::path::Path::new(&format!("/proc/{}", first.as_str().unwrap())).exists());
    let odd = json!({ "workspaceCommandId": "service:idle", "runtimeServiceId": left[0].id });
    let (status, told) = act(&w, &base, "stop", STRANGER, odd).await;
    assert_eq!(status, invalid, "{told}");
    // It can be stopped when the workspace has no folder any more.
    let (status, told) = w.send("PATCH", &base, STRANGER, Some(moved)).await;
    assert_eq!(status, ok, "{told}");
    let (status, told) = act(&w, &base, "start", STRANGER, json!({})).await;
    assert_eq!(status, invalid, "{told}");
    let (status, told) = act(&w, &base, "stop", STRANGER, json!({})).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(found(&told, "idle")["status"], "stopped");
    let _ = std::fs::remove_dir_all(&folder);
}

/// Lists of working copies: what they hold, and what they leave out for
/// whom.
#[tokio::test]
async fn working_copies_are_listed_for_who_may_read_them() {
    let w = World::new().await;
    let company = w.company.to_string();
    let list = format!("/api/companies/{company}/execution-workspaces");
    let overview = format!("/api/companies/{company}/workspace-overview");
    let site = w.store.create_project(w.company, None, "Site", None).await;
    let site = site.unwrap().id;
    let vault = w.private_project().await;
    let make = async |name: &str, project: Uuid, mode: &str, status: &str, used: &str| {
        let id = Uuid::now_v7().to_string();
        let metadata = json!({ "config": { "provisionCommand": "API_KEY=hidden-word make" } });
        w.exec(
            "INSERT INTO execution_workspaces (id, company_id, project_id, mode, strategy_type, \
             name, status, branch_name, last_used_at, metadata_json, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, 'git_worktree', ?5, ?6, 'b', ?7, ?8, ?9, ?9)",
            &[
                &id,
                &company,
                &project.to_string(),
                mode,
                name,
                status,
                used,
                &metadata.to_string(),
                STAMP,
            ],
        )
        .await;
        id
    };
    let own = "isolated_workspace";
    let old = make("Old", site, own, "active", "2026-01-01T00:00:00.000Z").await;
    let new = make("New", site, own, "in_review", "2026-01-02T00:00:00.000Z").await;
    let gone = make("Gone", site, own, "archived", "2026-01-03T00:00:00.000Z").await;
    let shared = make(
        "Shared",
        site,
        "shared_workspace",
        "active",
        "2026-01-04T00:00:00.000Z",
    );
    let shared = shared.await;
    let hidden = make("Hidden", vault, own, "active", "2026-01-05T00:00:00.000Z").await;

    assert_eq!(w.ids(&list, STRANGER).await, [&*shared, &gone, &new, &old]);
    assert_eq!(w.ids(&list, ADMIN).await[0], hidden);
    for (query, expected) in [
        ("status=active,in_review", vec![&shared, &new, &old]),
        ("reuseEligible=true", vec![&new, &old]),
        ("selectableForTask=true", vec![&shared, &old]),
        ("summary=true&limit=2", vec![&old, &new]),
        (&format!("summary=true&cursor={new}"), vec![&gone, &shared]),
        (&format!("ids={old},{hidden}"), vec![&old]),
        (&format!("projectId={vault}"), vec![]),
    ] {
        let found = w.ids(&format!("{list}?{query}"), STRANGER).await;
        assert!(found.iter().eq(expected), "{query} {found:?}");
    }
    let (_, rows) = w.send("GET", &list, STRANGER, None).await;
    assert!(!rows.to_string().contains("hidden-word"), "{rows}");
    assert!(rows[0]["config"]["provisionCommand"].is_string(), "{rows}");
    let (_, rows) = w
        .send("GET", &format!("{list}?summary=true"), STRANGER, None)
        .await;
    assert_eq!(rows[0].as_object().unwrap().len(), 8, "{rows}");
    let (_, row) = w
        .send(
            "GET",
            &format!("/api/execution-workspaces/{old}"),
            STRANGER,
            None,
        )
        .await;
    assert!(!row.to_string().contains("hidden-word"), "{row}");

    // The overview counts only what is seen, and names the newest tasks.
    for at in 0..6 {
        let task = w.task(&format!("Task {at}"), Some(site)).await;
        w.exec(
            "UPDATE issues SET execution_workspace_id = ?1 WHERE id = ?2",
            &[&new, &task.to_string()],
        )
        .await;
    }
    let (status, page) = w
        .send("GET", &format!("{overview}?limit=2"), STRANGER, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], 3, "{page}");
    assert_eq!(
        (&page["hasMore"], &page["nextOffset"]),
        (&json!(true), &json!(2))
    );
    let row = &page["items"][1];
    assert_eq!(row["workspaceId"], new.as_str());
    assert_eq!(row["linkedIssueCount"], 6);
    assert_eq!(row["linkedIssues"].as_array().unwrap().len(), 4);
    assert_eq!(row["projectUrlKey"], "site");
    let (_, page) = w
        .send(
            "GET",
            &format!("{overview}?status=archived"),
            STRANGER,
            None,
        )
        .await;
    assert_eq!(page["items"][0]["workspaceId"], gone.as_str());
    assert_eq!(
        (&page["total"], &page["nextOffset"]),
        (&json!(1), &Value::Null)
    );

    // One private task hides the working copy it is in from others.
    let secret = w.task("Mine", Some(site)).await;
    w.exec(
        "UPDATE issues SET execution_workspace_id = ?1, visibility = 'private', \
         privacy_root_issue_id = id WHERE id = ?2",
        &[&old, &secret.to_string()],
    )
    .await;
    assert_eq!(w.ids(&list, STRANGER).await, [&*shared, &gone, &new]);
    // It goes on hiding it once it is gone, as its name may tell of it.
    let held = json!({ "_issuePrivacySources": { secret.to_string(): true } });
    let set = "UPDATE execution_workspaces SET metadata_json = ? WHERE id = ?";
    w.exec(set, &[&held.to_string(), &old]).await;
    let one = format!("/api/execution-workspaces/{old}");
    let (status, row) = w.send("GET", &one, OWNER, None).await;
    assert_eq!(status, StatusCode::OK, "{row}");
    assert!(!row.to_string().contains(&secret.to_string()), "{row}");
    w.run("DELETE FROM issues WHERE id = ?", secret).await;
    assert_eq!(w.ids(&list, STRANGER).await, [&*shared, &gone, &new]);
    let (status, _) = w.send("GET", &one, STRANGER, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(w.ids(&list, VIEWER).await, [&*shared, &gone, &new]);

    for query in [
        "limit=0",
        "limit=101",
        "offset=-1",
        "status=odd",
        "projectId=x",
        "odd=1",
    ] {
        let path = format!("{overview}?{query}");
        let (status, _) = w.send("GET", &path, STRANGER, None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
    }
    for query in [
        "ids=",
        "ids=x",
        "summary=true&limit=102",
        "summary=true&cursor=x",
    ] {
        let path = format!("{list}?{query}");
        let (status, _) = w.send("GET", &path, STRANGER, None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
    }
    let low = json!({ "authorizationPolicy": { "trustPreset": "low_trust_review" } });
    assert_eq!(w.send("GET", &list, AGENT, None).await.0, StatusCode::OK);
    w.exec(
        "UPDATE agents SET permissions = ?1 WHERE id = ?2",
        &[&low.to_string(), &w.agent.to_string()],
    )
    .await;
    let single = format!("/api/execution-workspaces/{new}");
    for path in [&list, &overview, &single] {
        let (status, _) = w.send("GET", path, AGENT, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
}

/// The services shown are those set up now, in their order; a workspace that
/// shares the folder of its project has the ones of that folder.
#[tokio::test]
async fn working_copies_show_the_services_set_up_for_them() {
    use paperclip_db::project_workspaces::{WorkspaceChange, WorkspacePlace};

    let w = World::new().await;
    let company = w.company.to_string();
    let site = w.store.create_project(w.company, None, "Site", None).await;
    let site = site.unwrap().id;
    let runtime = json!({ "workspaceRuntime": { "services": [
        { "name": "web", "command": "serve" },
        { "name": "api", "command": "serve api" },
    ] } });
    let new = WorkspaceChange {
        repo_url: Some(Some("https://host.test/site".to_owned())),
        runtime_config: Some(runtime.as_object().cloned()),
        ..WorkspaceChange::default()
    };
    let place = WorkspacePlace {
        company_id: w.company,
        project_id: site,
        may_name_folder: true,
    };
    let folder = w.store.create_project_workspace(place, &new).await.unwrap();
    let folder = folder["id"].as_str().unwrap().to_owned();
    let task = w.task("Build it", Some(site)).await;
    let make = async |mode: &str| {
        let id = Uuid::now_v7().to_string();
        w.exec(
            "INSERT INTO execution_workspaces (id, company_id, project_id, project_workspace_id, \
             mode, strategy_type, name, status, cleanup_reason, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, 'x', 'Copy', 'active', 'API_KEY=hidden-word rm', ?6, ?6)",
            &[&id, &company, &site.to_string(), &folder, mode, STAMP],
        )
        .await;
        id
    };
    let shared = make("shared_workspace").await;
    let apart = make("isolated_workspace").await;
    let serve = async |command: &str, status: &str, of: Option<&String>, at: &str| {
        let scope = if of.is_some() {
            "execution_workspace"
        } else {
            "project_workspace"
        };
        let id = Uuid::now_v7().to_string();
        w.exec(
            "INSERT INTO workspace_runtime_services (id, company_id, project_id, \
             project_workspace_id, scope_type, scope_id, service_name, status, lifecycle, command, \
             command_id, url, exposure_json, health_status, created_at, updated_at) VALUES (?1, \
             ?2, ?3, ?4, ?5, ?4, ?6, ?7, 'shared', 'TOKEN=hidden-word serve', ?6, \
             'http://127.0.0.1:1/?token=hidden-word', '{\"apiKey\":\"hidden-word\"}', 'healthy', \
             ?8, ?8)",
            &[
                &id,
                &company,
                &site.to_string(),
                &folder,
                scope,
                command,
                status,
                at,
            ],
        )
        .await;
        if let Some(of) = of {
            let set =
                "UPDATE workspace_runtime_services SET execution_workspace_id = ? WHERE id = ?";
            w.exec(set, &[of, &id]).await;
        }
    };
    // The one taken out of the settings is the newest and still runs.
    serve("service:api", "running", None, "2026-01-02T00:00:00.000Z").await;
    serve("service:web", "stopped", None, "2026-01-01T00:00:00.000Z").await;
    serve("service:old", "running", None, "2026-01-03T00:00:00.000Z").await;
    serve("own", "running", Some(&apart), STAMP).await;

    let names = |workspace: &Value| -> Vec<String> {
        let services = workspace["runtimeServices"].as_array().unwrap().iter();
        let names = services.map(|service| service["serviceName"].as_str().unwrap().to_owned());
        names.collect()
    };
    let list = format!("/api/companies/{company}/execution-workspaces");
    let (_, rows) = w.send("GET", &list, STRANGER, None).await;
    for (id, expected) in [
        (&shared, vec!["service:web", "service:api"]),
        (&apart, vec!["own"]),
    ] {
        let mut rows = rows.as_array().unwrap().iter();
        let row = rows.find(|row| row["id"] == id.as_str()).unwrap();
        let path = format!("/api/execution-workspaces/{id}");
        let (status, one) = w.send("GET", &path, STRANGER, None).await;
        assert_eq!(status, StatusCode::OK, "{one}");
        for shown in [row, &one] {
            assert_eq!(names(shown), expected, "{shown}");
            let text = shown.to_string();
            assert!(!text.contains("hidden-word"), "{text}");
            assert!(!text.contains("commandId") && shown["folder"].is_null());
        }
    }
    let path = format!("/api/companies/{company}/workspace-overview");
    let (_, page) = w.send("GET", &path, STRANGER, None).await;
    assert!(!page.to_string().contains("hidden-word"), "{page}");
    let mut items = page["items"].as_array().unwrap().iter();
    let item = items.find(|item| item["workspaceId"] == shared.as_str());
    let item = item.unwrap();
    assert_eq!(item["serviceCount"], 2, "{item}");
    assert_eq!(item["runningServiceCount"], 1, "{item}");
    assert_eq!(item["primaryService"]["serviceName"], "service:api");
    assert_eq!(item["hasRuntimeConfig"], true);

    // A run is told of the live ones only, and of no metadata.
    let set = "UPDATE issues SET execution_workspace_id = ? WHERE id = ?";
    w.exec(set, &[&shared, &task.to_string()]).await;
    let path = format!("/api/issues/{task}/heartbeat-context");
    let (status, context) = w.send("GET", &path, STRANGER, None).await;
    assert_eq!(status, StatusCode::OK, "{context}");
    let told = &context["currentExecutionWorkspace"];
    assert_eq!(names(told), ["service:api"], "{told}");
    assert!(told["metadata"].is_null() && !told.to_string().contains("hidden-word"));
}

/// The project's folder first, then the one of the agent, then one of the
/// server's own.
#[cfg(unix)]
#[tokio::test]
async fn a_run_works_in_the_folder_of_its_project() {
    use std::os::unix::fs::PermissionsExt;

    use paperclip_db::project_workspaces::{WorkspaceChange, WorkspacePlace};
    use paperclip_domain::HeartbeatRunStatus;
    use paperclip_server::services::heartbeat;
    use tokio_util::sync::CancellationToken;

    let w = World::new().await;
    let site = w.store.create_project(w.company, None, "Site", None).await;
    let site = site.unwrap().id;
    let place = WorkspacePlace {
        company_id: w.company,
        project_id: site,
        may_name_folder: true,
    };
    let [first, second, home, of_agent] =
        std::array::from_fn(|_| work_folder().canonicalize().unwrap());
    let add = async |cwd: &std::path::Path| {
        let new = WorkspaceChange {
            cwd: Some(Some(cwd.to_string_lossy().into_owned())),
            ..WorkspaceChange::default()
        };
        let made = w.store.create_project_workspace(place, &new).await.unwrap();
        made["id"].as_str().unwrap().to_owned()
    };
    let primary = add(&first).await;
    let other = add(&second).await;
    // The settings of an agent cannot say where it works.
    let script = "pwd -P; printf '%s|%s|%s|%s' \"$(pwd -P)\" \"$PAPERCLIP_WORKSPACE_CWD\" \
                  \"$PAPERCLIP_WORKSPACE_SOURCE\" \"$PAPERCLIP_WORKSPACE_ID\" > \"$0\"";
    let marker = home.join("found");
    let configure = async |cwd: Option<&std::path::Path>| {
        let mut config = json!({
            "command": "sh",
            "args": ["-c", script, marker.to_string_lossy()],
            "env": { "PAPERCLIP_WORKSPACE_ID": "spoofed" },
        });
        if let Some(cwd) = cwd {
            config["cwd"] = json!(cwd.to_string_lossy());
        }
        let set = "UPDATE agents SET adapter_config = ? WHERE id = ?";
        w.exec(set, &[&config.to_string(), &w.agent.to_string()])
            .await;
    };
    let assign = async |task: Uuid| {
        let set = "UPDATE issues SET assignee_agent_id = ? WHERE id = ?";
        w.exec(set, &[&w.agent.to_string(), &task.to_string()])
            .await;
    };
    let registry = paperclip_adapters::Registry::new();
    let work = async |task: Option<Uuid>| -> Result<String, String> {
        w.lets_time_pass().await;
        let _ = std::fs::remove_file(&marker);
        let payload = task.map_or(json!({}), |task| json!({ "issueId": task }));
        w.store
            .enqueue_wakeup(
                w.company,
                w.agent,
                task,
                "on_demand",
                None,
                &payload,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let never = CancellationToken::new();
        let host = RunHost::at(&home);
        let done = heartbeat::run_once_with_shutdown(
            &w.store,
            &registry,
            w.agent,
            None,
            None,
            Some(&host),
            &never,
        );
        let run = done.await.unwrap().unwrap().run;
        if run.status == HeartbeatRunStatus::Failed {
            assert!(!marker.exists());
            return Err(run.error.unwrap_or_default());
        }
        let found = std::fs::read_to_string(&marker).unwrap();
        // It may name its own files in what it says.
        let said: Option<String> =
            sqlx::query_scalar("SELECT stdout_excerpt FROM heartbeat_runs WHERE id = ?")
                .bind(run.id.to_string())
                .fetch_one(w.store.pool())
                .await
                .unwrap();
        assert_eq!(said.unwrap().trim(), found.split('|').next().unwrap());
        Ok(found)
    };
    let found = |folder: &std::path::Path, source: &str, id: &str| {
        let folder = folder.display();
        Ok(format!("{folder}|{folder}|{source}|{id}"))
    };

    configure(Some(&of_agent)).await;
    let task = w.task("Build it", Some(site)).await;
    assign(task).await;
    let expected = found(&first, "project_primary", &primary);
    assert_eq!(work(Some(task)).await, expected);
    let named = "UPDATE issues SET project_workspace_id = ? WHERE id = ?";
    w.exec(named, &[&other, &task.to_string()]).await;
    let expected = found(&second, "project_primary", &other);
    assert_eq!(work(Some(task)).await, expected);
    // The next one counts when it is gone; without any, nothing runs, and
    // the reason names no path.
    std::fs::remove_dir_all(&second).unwrap();
    let expected = found(&first, "project_primary", &primary);
    assert_eq!(work(Some(task)).await, expected);
    std::fs::remove_dir_all(&first).unwrap();
    let why = work(Some(task)).await.unwrap_err();
    assert!(why.contains("is not there"), "{why}");
    assert!(!why.contains(&*first.to_string_lossy()), "{why}");

    // One it names that has no folder is not passed over for another.
    let bare = WorkspaceChange {
        repo_url: Some(Some("https://host.test/a".to_owned())),
        ..WorkspaceChange::default()
    };
    let bare = w.store.create_project_workspace(place, &bare).await;
    let bare = bare.unwrap()["id"].as_str().unwrap().to_owned();
    w.exec(named, &[&bare, &task.to_string()]).await;
    let why = work(Some(task)).await.unwrap_err();
    assert!(why.contains("has no folder"), "{why}");

    // One with a repository of GitHub works in the checkout of that, as it is.
    let address = "https://github.com/acme/site";
    let change = WorkspaceChange {
        repo_url: Some(Some("https://github.com/Acme/site.git".to_owned())),
        ..WorkspaceChange::default()
    };
    let id = Uuid::parse_str(&bare).unwrap();
    let changed = w.store.update_project_workspace(place, id, &change).await;
    changed.unwrap();
    let hash = paperclip_server::auth::sha256_hex(address);
    let checkout = home.join("project-repositories").join(&bare);
    let checkout = checkout.join(&hash[..16]).join("repository");
    std::fs::create_dir_all(checkout.join(".git")).unwrap();
    let expected = found(&checkout, "project_primary", &bare);
    assert_eq!(work(Some(task)).await, expected);
    // Also when no task names it, before others that have a folder.
    std::fs::create_dir(&first).unwrap();
    w.exec(
        "UPDATE issues SET project_workspace_id = NULL WHERE id = ?",
        &[&task.to_string()],
    )
    .await;
    let main = "UPDATE project_workspaces SET is_primary = CASE WHEN id = ? THEN 1 ELSE 0 END";
    w.exec(main, &[&bare]).await;
    assert_eq!(work(Some(task)).await, expected);
    // One that cannot be fetched ends the run, and no other takes its place.
    std::fs::remove_dir_all(home.join("project-repositories")).unwrap();
    let odd = "UPDATE project_workspaces SET repo_ref = 'a b' WHERE id = ?";
    w.exec(odd, &[&bare]).await;
    let why = work(Some(task)).await.unwrap_err();
    assert!(why.contains("is not a name for git"), "{why}");
    w.exec(main, &[&primary]).await;
    std::fs::remove_dir(&first).unwrap();

    let loose = w.task("No project", None).await;
    assign(loose).await;
    let expected = found(&of_agent, "task_session", "");
    assert_eq!(work(Some(loose)).await, expected);
    // The folders of the server's own are closed to others, also when they
    // were there before.
    let all = home.join("run-folders");
    std::fs::create_dir(&all).unwrap();
    std::fs::set_permissions(&all, std::fs::Permissions::from_mode(0o755)).unwrap();
    configure(None).await;
    let own = home.join("run-folders/tasks").join(loose.to_string());
    let expected = found(&own, "task_session", "");
    assert_eq!(work(Some(loose)).await, expected);
    for folder in [&all, &own] {
        let mode = std::fs::metadata(folder).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
    let own = home.join("run-folders/agents").join(w.agent.to_string());
    assert_eq!(work(None).await, found(&own, "agent_home", ""));
    for folder in [home, of_agent] {
        let _ = std::fs::remove_dir_all(&folder);
    }
}

/// A task gets a worktree of its own when its project says so, and keeps it.
#[cfg(unix)]
#[tokio::test]
async fn a_run_gets_the_worktree_of_its_task() {
    use paperclip_db::project_workspaces::{WorkspaceChange, WorkspacePlace};
    use paperclip_db::workspace_services::{NewWorkspaceService, ServiceSite};
    use paperclip_domain::HeartbeatRunStatus;
    use paperclip_server::services::heartbeat;
    use tokio_util::sync::CancellationToken;

    let w = World::new().await;
    let site = w.store.create_project(w.company, None, "Site", None).await;
    let site = site.unwrap().id;
    let place = WorkspacePlace {
        company_id: w.company,
        project_id: site,
        may_name_folder: true,
    };
    let [repository, home] = std::array::from_fn(|_| work_folder().canonicalize().unwrap());
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["commit", "-q", "--allow-empty", "-m", "one"],
    ] {
        let done = std::process::Command::new("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.test"])
            .args(args)
            .current_dir(&repository)
            .status();
        assert!(done.unwrap().success());
    }
    let new = WorkspaceChange {
        cwd: Some(Some(repository.to_string_lossy().into_owned())),
        ..WorkspaceChange::default()
    };
    let made = w.store.create_project_workspace(place, &new).await.unwrap();
    let workspace = made["id"].as_str().unwrap().to_owned();

    let marker = home.join("found");
    let script = "printf '%s|' \"$(pwd -P)\" \"$PAPERCLIP_WORKSPACE_CWD\" \
                  \"$PAPERCLIP_WORKSPACE_STRATEGY\" \"$PAPERCLIP_WORKSPACE_BRANCH\" \
                  \"$PAPERCLIP_WORKSPACE_WORKTREE_PATH\" \"$PAPERCLIP_WORKSPACE_ID\" > \"$0\"; \
                  touch work";
    let config = json!({
        "command": "sh",
        "args": ["-c", script, marker.to_string_lossy()],
        "env": { "PAPERCLIP_WORKSPACE_BRANCH": "spoofed" },
    });
    let set = "UPDATE agents SET adapter_config = ? WHERE id = ?";
    w.exec(set, &[&config.to_string(), &w.agent.to_string()])
        .await;
    let registry = paperclip_adapters::Registry::new();
    let work = async |task: Uuid| -> Result<Vec<String>, String> {
        w.lets_time_pass().await;
        let _ = std::fs::remove_file(&marker);
        let assigned = "UPDATE issues SET assignee_agent_id = ? WHERE id = ?";
        w.exec(assigned, &[&w.agent.to_string(), &task.to_string()])
            .await;
        let payload = json!({ "issueId": task });
        let agent = w.agent;
        let woken = w.store.enqueue_wakeup(
            w.company,
            agent,
            Some(task),
            "on_demand",
            None,
            &payload,
            None,
            None,
            None,
        );
        woken.await.unwrap();
        let never = CancellationToken::new();
        let host = RunHost::at(&home);
        let home = Some(&host);
        let done =
            heartbeat::run_once_with_shutdown(&w.store, &registry, agent, None, None, home, &never);
        let run = done.await.unwrap().unwrap().run;
        if run.status == HeartbeatRunStatus::Failed {
            assert!(!marker.exists());
            let why = run.error.unwrap_or_default();
            assert!(!why.contains(&*repository.to_string_lossy()), "{why}");
            return Err(why);
        }
        let found = std::fs::read_to_string(&marker).unwrap();
        Ok(found.split('|').map(str::to_owned).collect())
    };
    let known = async || -> Vec<(String, String, String)> {
        let all = "SELECT id, provider_ref, metadata_json FROM execution_workspaces";
        let all = sqlx::query_as(all).fetch_all(w.store.pool()).await;
        all.unwrap()
    };
    let bound = async |task: Uuid| -> Option<String> {
        let sql = "SELECT execution_workspace_id FROM issues WHERE id = ?";
        let id = sqlx::query_scalar(sql).bind(task.to_string());
        id.fetch_one(w.store.pool()).await.unwrap()
    };
    let policy = async |strategy: Value| {
        let policy = json!({
            "enabled": true, "defaultMode": "isolated_workspace", "workspaceStrategy": strategy,
        });
        let store = &w.store;
        let set = store.set_project_execution_policy(w.company, site, &policy);
        set.await.unwrap();
    };

    // Until the installation allows it, tasks share the folder.
    let task = w.task("Build it", Some(site)).await;
    policy(json!({ "type": "git_worktree" })).await;
    let shared = repository.to_string_lossy().into_owned();
    let found = work(task).await.unwrap();
    let expected = [&*shared, &shared, "project_primary", "", "", &workspace, ""];
    assert_eq!(found, expected);
    assert!(known().await.is_empty());

    let settings = "/api/instance/settings/experimental";
    let on = json!({ "enableIsolatedWorkspaces": true });
    let (status, told) = w.send("PATCH", settings, ADMIN, Some(on)).await;
    assert_eq!(status, StatusCode::OK, "{told}");
    let name = w.store.get_issue(task).await.unwrap().identifier.unwrap();
    let branch = format!("{name}-build-it");
    let folder = repository.join(".paperclip/worktrees").join(&branch);
    let path = folder.to_string_lossy().into_owned();
    let expected = [
        &*path,
        &path,
        "git_worktree",
        &branch,
        &path,
        &workspace,
        "",
    ];
    assert_eq!(work(task).await.unwrap(), expected);
    let rows = known().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, path);
    // The task goes on hiding it when it is gone.
    let metadata: Value = serde_json::from_str(&rows[0].2).unwrap();
    assert_eq!(metadata["_issuePrivacySources"][task.to_string()], true);
    assert_eq!(metadata["createdByRuntime"], true);
    assert_eq!(bound(task).await.as_ref(), Some(&rows[0].0));

    // It is the same one later, with its work, whatever the task is called.
    std::fs::write(folder.join("mine"), "work").unwrap();
    let renamed = "UPDATE issues SET title = 'Other' WHERE id = ?";
    w.exec(renamed, &[&task.to_string()]).await;
    assert_eq!(work(task).await.unwrap(), expected);
    assert!(folder.join("mine").exists());
    assert_eq!(known().await.len(), 1);

    // Also when it was tied to another one meanwhile.
    let untied = "UPDATE issues SET execution_workspace_id = NULL WHERE id = ?";
    w.exec(untied, &[&task.to_string()]).await;
    assert_eq!(work(task).await.unwrap(), expected);
    assert_eq!(bound(task).await.as_ref(), Some(&rows[0].0));
    assert_eq!(known().await.len(), 1);

    // When the branch is gone with the folder, that is said, and what still
    // ran there is ended.
    let tree = ServiceSite::Task {
        company_id: w.company,
        workspace_id: rows[0].0.parse().unwrap(),
    };
    let service = NewWorkspaceService {
        command_id: "service:web".to_owned(),
        name: "web".to_owned(),
        ..NewWorkspaceService::default()
    };
    let started = w.store.start_workspace_service(tree, &service).await;
    started.unwrap();
    for args in [
        &["worktree", "remove", "--force", &path][..],
        &["branch", "-q", "-D", &branch],
    ] {
        let mut git = std::process::Command::new("git");
        let done = git.args(args).current_dir(&repository).status();
        assert!(done.unwrap().success());
    }
    assert_eq!(work(task).await.unwrap(), expected);
    let told: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM heartbeat_run_events WHERE level = 'warn' \
         AND message LIKE '%earlier commits of this task are not in it%'",
    )
    .fetch_one(w.store.pool())
    .await
    .unwrap();
    assert_eq!(told, 1);
    assert!(w.store.live_workspace_services().await.unwrap().is_empty());

    // Another task does not get into it by its name, nor into one nobody
    // here knows of.
    let other = w.task("Next", Some(site)).await;
    let loose = std::process::Command::new("git")
        .args(["worktree", "add", "-q", "-b", "loose"])
        .arg(repository.join(".paperclip/worktrees/loose"))
        .current_dir(&repository)
        .status();
    assert!(loose.unwrap().success());
    // Nor to its commits by a folder elsewhere.
    let elsewhere = home.join("trees");
    for (template, parent, why) in [
        (&*branch, None, "another task"),
        (&*branch, Some(&elsewhere), "another task"),
        ("loose", None, "is no worktree of it"),
    ] {
        policy(json!({
            "type": "git_worktree", "branchTemplate": template, "worktreeParentDir": parent,
        }))
        .await;
        let said = work(other).await.unwrap_err();
        assert!(said.contains(why), "{said}");
        assert_eq!(known().await.len(), 1);
        assert_eq!(bound(other).await, None);
    }

    // What the project set up runs first, from the folder of the project
    // and in the worktree. The run does not begin where that fails.
    let script = "echo \"$PAPERCLIP_WORKSPACE_CREATED $PAPERCLIP_ISSUE_TITLE\" >> \"$1\"\n\
                  pwd -P >> \"$1\"\necho hidden-word\nexit \"$(cat \"$2\")\"\n";
    std::fs::write(repository.join("up.sh"), script).unwrap();
    let (told_in, ends) = (home.join("prepared"), home.join("ends"));
    std::fs::write(&ends, "3").unwrap();
    let (at, how) = (told_in.to_string_lossy(), ends.to_string_lossy());
    let command = format!("sh ./up.sh '{at}' '{how}'");
    policy(json!({ "type": "git_worktree", "provisionCommand": command })).await;
    let third = w.task("Third $(id)", Some(site)).await;
    let said = work(third).await.unwrap_err();
    assert!(
        said.contains("exit code 3") && !said.contains("hidden-word"),
        "{said}"
    );
    std::fs::write(&ends, "0").unwrap();
    let place = work(third).await.unwrap().remove(0);
    work(third).await.unwrap();
    let expected: String = ["true", "true", "false"]
        .iter()
        .map(|first| format!("{first} Third $(id)\n{place}\n"))
        .collect();
    assert_eq!(std::fs::read_to_string(&told_in).unwrap(), expected);
    let tree = bound(third).await.unwrap();
    let operations = format!("/api/execution-workspaces/{tree}/workspace-operations");
    let (status, told) = w.send("GET", &operations, STRANGER, None).await;
    assert_eq!(status, StatusCode::OK, "{told}");
    let ended = told.as_array().unwrap().iter();
    let ended: Vec<&str> = ended.map(|one| one["status"].as_str().unwrap()).collect();
    assert_eq!(ended, ["succeeded", "succeeded", "failed"]);
    let last = &told[0];
    assert_eq!(last["phase"], "workspace_provision");
    let of_run = last["heartbeatRunId"].as_str().unwrap();
    let of_run = format!("/api/heartbeat-runs/{of_run}/workspace-operations");
    let log = last["id"].as_str().unwrap();
    let log = format!("/api/workspace-operations/{log}/log");
    let (_, of_this) = w.send("GET", &of_run, STRANGER, None).await;
    assert_eq!(of_this.as_array().unwrap().len(), 1, "{of_this}");
    let (_, wrote) = w.send("GET", &log, STRANGER, None).await;
    assert!(wrote["content"].as_str().unwrap().contains("hidden-word"));

    // Not on a branch that somebody named who may not name commands, until
    // somebody who may says it as well.
    let named = "UPDATE issues SET workspace_refs_unconfirmed = 1 WHERE id = ?";
    w.exec(named, &[&third.to_string()]).await;
    let said = work(third).await.unwrap_err();
    assert!(said.contains("may configure agents"), "{said}");
    let settings = json!({ "executionWorkspaceSettings": { "mode": "isolated_workspace" } });
    let path = format!("/api/issues/{third}");
    let (status, told) = w.send("PATCH", &path, STRANGER, Some(settings)).await;
    assert_eq!(status, StatusCode::OK, "{told}");
    work(third).await.unwrap();

    // The same for the ref of the project's workspace.
    let refs = "UPDATE project_workspaces SET repo_ref = 'main', refs_unconfirmed = 1 WHERE id = ?";
    w.exec(refs, &[&workspace]).await;
    let said = work(third).await.unwrap_err();
    assert!(said.contains("may configure agents"), "{said}");
    w.plain_member().await;
    w.exec(
        "INSERT INTO principal_permission_grants (id, company_id, principal_type, principal_id, \
         permission_key, created_at, updated_at) SELECT 'p', ?1, 'user', id, 'tasks:assign', \
         ?2, ?2 FROM \"user\" WHERE email = 'plain@example.test'",
        &[&w.company.to_string(), STAMP],
    )
    .await;
    let all = format!("/api/projects/{site}/workspaces");
    let one = format!("{all}/{workspace}");
    let (ok, forbidden) = (StatusCode::OK, StatusCode::FORBIDDEN);
    let repo = "https://host.test/other";
    for (method, path, key, body, expected) in [
        ("PATCH", &one, PLAIN, json!({ "name": "Site" }), ok),
        (
            "PATCH",
            &one,
            PLAIN,
            json!({ "repoRef": "other" }),
            forbidden,
        ),
        (
            "PATCH",
            &one,
            PLAIN,
            json!({ "defaultRef": "other" }),
            forbidden,
        ),
        ("PATCH", &one, PLAIN, json!({ "repoUrl": repo }), forbidden),
        (
            "PATCH",
            &one,
            PLAIN,
            json!({ "isPrimary": false }),
            forbidden,
        ),
        ("POST", &all, PLAIN, json!({ "repoUrl": repo }), forbidden),
        ("DELETE", &one, PLAIN, Value::Null, forbidden),
        // Said again as it is: no change, and no word of one who may.
        ("PATCH", &one, PLAIN, json!({ "repoRef": "main" }), ok),
    ] {
        let sent = Some(body.clone()).filter(|body| !body.is_null());
        let (status, told) = w.send(method, path, key, sent).await;
        assert_eq!(status, expected, "{method} {body} {told}");
    }
    assert!(work(third).await.is_err());
    // A worktree that was made meanwhile, without commands, remembers it.
    let command = format!("sh ./up.sh '{at}' '{how}'");
    policy(json!({ "type": "git_worktree" })).await;
    let fourth = w.task("Fourth", Some(site)).await;
    work(fourth).await.unwrap();
    policy(json!({ "type": "git_worktree", "provisionCommand": command })).await;
    let same = Some(json!({ "repoRef": "main" }));
    let (status, told) = w.send("PATCH", &one, STRANGER, same).await;
    assert_eq!(
        (status, &told["refsConfirmed"]),
        (ok, &json!(true)),
        "{told}"
    );
    work(third).await.unwrap();
    let from = "UPDATE project_workspaces SET repo_ref = ? WHERE id = ?";
    w.exec(from, &["HEAD", &workspace]).await;
    let said = work(fourth).await.unwrap_err();
    assert!(said.contains("close the workspace"), "{said}");
    // Also once it is closed, as long as its branch is there.
    let tree = bound(fourth).await.unwrap();
    let mark = |closed: &str| {
        let closed = closed.to_owned();
        let (w, tree) = (&w, &tree);
        async move {
            let sql = "UPDATE execution_workspaces SET status = CASE WHEN ?1 = '' THEN 'active' \
                 ELSE 'archived' END, closed_at = NULLIF(?1, '') WHERE id = ?2";
            w.exec(sql, &[&closed, tree]).await;
        }
    };
    let git = |args: &[&str]| {
        let mut git = std::process::Command::new("git");
        let done = git.args(args).current_dir(&repository).status();
        assert!(done.unwrap().success(), "{args:?}");
    };
    let sql = "SELECT provider_ref FROM execution_workspaces WHERE id = ?";
    let folder = sqlx::query_scalar(sql).bind(&tree);
    let folder: String = folder.fetch_one(w.store.pool()).await.unwrap();
    git(&["worktree", "remove", "--force", &folder]);
    mark(STAMP).await;
    let said = work(fourth).await.unwrap_err();
    assert!(said.contains("delete its branch"), "{said}");
    // A run that is refused leaves it closed.
    let sql = "SELECT status FROM execution_workspaces WHERE id = ?";
    let state: String = sqlx::query_scalar(sql)
        .bind(&tree)
        .fetch_one(w.store.pool())
        .await
        .unwrap();
    assert_eq!(state, "archived");
    mark("").await;
    w.exec(from, &["main", &workspace]).await;
    work(fourth).await.unwrap();
    // What was asked for is not to be had any more. Closed, and without its
    // branch, the task begins anew.
    let remember = "UPDATE execution_workspaces SET metadata_json = json_set(metadata_json, \
         '$.notAgreed', 'theirs') WHERE id = ?";
    w.exec(remember, &[&tree]).await;
    assert!(work(fourth).await.is_err());
    let sql = "SELECT branch_name FROM execution_workspaces WHERE id = ?";
    let named: String = sqlx::query_scalar(sql)
        .bind(&tree)
        .fetch_one(w.store.pool())
        .await
        .unwrap();
    git(&["worktree", "remove", "--force", &folder]);
    mark(STAMP).await;
    assert!(work(fourth).await.is_err());
    git(&["branch", "-D", &named]);
    work(fourth).await.unwrap();
    // It is the same workspace, open again.
    assert_eq!(bound(fourth).await.unwrap(), tree);
    let (status, told) = w
        .send(
            "GET",
            &format!("/api/execution-workspaces/{tree}"),
            STRANGER,
            None,
        )
        .await;
    assert_eq!((status, &told["status"]), (ok, &json!("active")), "{told}");
    assert_eq!(told["closedAt"], Value::Null);

    // Opening it again that broke off goes on, and says where the work is.
    // When that fails, it is closed as before.
    let folder: String = {
        let sql = "SELECT provider_ref FROM execution_workspaces WHERE id = ?";
        let folder = sqlx::query_scalar(sql).bind(&tree);
        folder.fetch_one(w.store.pool()).await.unwrap()
    };
    let break_off = async || {
        git(&["worktree", "remove", "--force", &folder]);
        let begun = "UPDATE execution_workspaces SET metadata_json = json_set(metadata_json, \
             '$.reopening', json('{\"closedAt\":\"2026-01-02T00:00:00Z\", \
             \"closing\":{\"rescued\":[\"the-rescue\"]}}')) WHERE id = ?";
        w.exec(begun, &[&tree]).await;
    };
    break_off().await;
    work(fourth).await.unwrap();
    let told: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM heartbeat_run_events WHERE level = 'warn' \
         AND message LIKE '%is open again%the-rescue%'",
    )
    .fetch_one(w.store.pool())
    .await
    .unwrap();
    assert_eq!(told, 1);
    break_off().await;
    let on: String = {
        let sql = "SELECT COALESCE(json_extract(metadata_json, '$.lastBranch'), branch_name) \
             FROM execution_workspaces WHERE id = ?";
        let on = sqlx::query_scalar(sql).bind(&tree);
        on.fetch_one(w.store.pool()).await.unwrap()
    };
    let elsewhere = home.join("elsewhere");
    let elsewhere = elsewhere.to_string_lossy();
    git(&["worktree", "add", "-q", "--force", &elsewhere, &on]);
    let said = work(fourth).await.unwrap_err();
    assert!(said.contains("checked out elsewhere"), "{said}");
    let sql = "SELECT status || ' ' || closed_at FROM execution_workspaces WHERE id = ?";
    let state = sqlx::query_scalar(sql).bind(&tree);
    let state: String = state.fetch_one(w.store.pool()).await.unwrap();
    assert_eq!(state, "archived 2026-01-02T00:00:00Z");
    // Another name in the settings gets the task a new one.
    policy(json!({ "type": "git_worktree", "branchTemplate": "another-name" })).await;
    work(fourth).await.unwrap();
    assert_ne!(bound(fourth).await.unwrap(), tree);

    // The same for what the settings of the project say. The name stays: what
    // was made from something else has to be closed first.
    let strategy = json!({ "type": "git_worktree", "provisionCommand": command,
        "baseRef": "main", "branchTemplate": "another-name" });
    policy(strategy.clone()).await;
    let set = json!({ "executionWorkspacePolicy": {
        "enabled": true, "defaultMode": "isolated_workspace", "workspaceStrategy": strategy } });
    let project = format!("/api/projects/{site}");
    for (key, agreed) in [(PLAIN, false), (STRANGER, true)] {
        assert!(work(fourth).await.is_err(), "{key}");
        let (status, told) = w.send("PATCH", &project, key, Some(set.clone())).await;
        assert_eq!(status, ok, "{told}");
        let done = work(fourth).await;
        assert_eq!(done.is_ok(), agreed, "{key} {done:?}");
    }

    // Who may not read the task reads nothing of what was done for it.
    let hide = "UPDATE issues SET visibility = 'private', privacy_root_issue_id = id WHERE id = ?";
    w.exec(hide, &[&third.to_string()]).await;
    for path in [&operations, &of_run, &log] {
        let (status, _) = w.send("GET", path, STRANGER, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    // The task has the last word.
    let shares = "UPDATE issues SET execution_workspace_settings = ? WHERE id = ?";
    let mode = json!({ "mode": "shared_workspace" }).to_string();
    w.exec(shares, &[&mode, &other.to_string()]).await;
    assert_eq!(work(other).await.unwrap()[0], shared);
    for folder in [repository, home] {
        let _ = std::fs::remove_dir_all(&folder);
    }
}

/// The services set up for a project run in the working copy of a task too,
/// each time in its own folder, until it is closed.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn services_run_in_the_working_copy_of_a_task() {
    use paperclip_adapters::git_worktree::{WorktreePlan, make_worktree};
    use paperclip_db::project_workspaces::{WorkspaceChange, WorkspacePlace};
    use paperclip_db::task_worktrees::{
        MadeWorktree, NewWorktree, WorktreeCommands, WorktreeOwner,
    };
    use paperclip_db::workspace_services::ServiceSite;
    use paperclip_server::services::workspace_services::{start_wanted, stop_all};
    let repository = work_folder().canonicalize().unwrap();
    let home = work_folder();
    let config = Config::from_getter(|key| {
        (key == "PAPERCLIP_HOME").then(|| home.to_string_lossy().into_owned())
    });
    let w = World::new().await;
    let server = AppState::new(w.store.clone(), config.unwrap());
    let w = World {
        router: app(server.clone()),
        ..w
    };
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["commit", "-q", "--allow-empty", "-m", "one"],
    ] {
        let done = std::process::Command::new("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.test"])
            .args(args)
            .current_dir(&repository)
            .status();
        assert!(done.unwrap().success());
    }
    let site = w.store.create_project(w.company, None, "Site", None).await;
    let site = site.unwrap().id;
    let place = WorkspacePlace {
        company_id: w.company,
        project_id: site,
        may_name_folder: true,
    };
    let runtime = json!({ "workspaceRuntime": { "commands": [
        {
            "name": "web", "kind": "service", "port": { "type": "auto" },
            "command": "exec timeout 120 python3 -m http.server $PORT --bind 127.0.0.1",
            "readiness": { "type": "http", "urlTemplate": "http://127.0.0.1:{{port}}/" },
        },
        { "name": "where", "kind": "job", "command": "pwd -P" },
        { "name": "idle", "kind": "service", "command": "exec sleep 120" },
    ] } });
    let new = WorkspaceChange {
        cwd: Some(Some(repository.to_string_lossy().into_owned())),
        runtime_config: Some(runtime.as_object().cloned()),
        ..WorkspaceChange::default()
    };
    let made = w.store.create_project_workspace(place, &new).await.unwrap();
    let workspace: Uuid = made["id"].as_str().unwrap().parse().unwrap();
    let task = w.task("Build it", Some(site)).await;
    let plan = WorktreePlan {
        folder: repository.clone(),
        branch: "one".to_owned(),
        login: None,
        ..WorktreePlan::default()
    };
    let made = make_worktree(&plan).await.unwrap();
    let owner = WorktreeOwner {
        company_id: w.company,
        issue_id: task,
        project_id: site,
        project_workspace_id: workspace,
    };
    let new = NewWorktree {
        repository: repository.to_string_lossy().into_owned(),
        folder: made.folder.to_string_lossy().into_owned(),
        branch: "one".to_owned(),
        taken: false,
        base: None,
        repo_url: None,
        reopened: None,
        branch_there: false,
        not_agreed: None,
    };
    let (known, _) = w.store.claim_worktree(&owner, &new).await.unwrap();
    let details = MadeWorktree {
        branch: made.branch,
        base: made.base,
        base_hash: made.base_hash,
        branch_created: true,
        commands: WorktreeCommands {
            runtime_provision: Some(
                "set -u; echo \"ready $PAPERCLIP_ISSUE_TITLE\"; \
                 : \"$PAPERCLIP_ISSUE_IDENTIFIER$PAPERCLIP_AGENT_NAME$PAPERCLIP_WORKSPACE_SOURCE\"; \
                 echo once >> before"
                    .to_owned(),
            ),
            ..WorktreeCommands::default()
        },
        prepared: true,
        not_agreed: None,
    };
    let folder = made.folder;
    let base = format!("/api/execution-workspaces/{}", known.id);
    let act = async |action: &str, key: &str, body: Value| {
        let kind = if action == "run" {
            "commands"
        } else {
            "services"
        };
        let path = format!("{base}/runtime-{kind}/{action}");
        w.send("POST", &path, key, Some(body)).await
    };
    let (ok, forbidden, conflict) = (StatusCode::OK, StatusCode::FORBIDDEN, StatusCode::CONFLICT);
    let state = |told: &Value, name: &str| -> Value {
        let rows = told["workspace"]["runtimeServices"].as_array().unwrap();
        let row = rows.iter().find(|row| row["serviceName"] == name);
        row.map_or(Value::Null, |row| row["status"].clone())
    };
    let ran = || std::fs::read_to_string(folder.join("before")).unwrap_or_default();

    assert_eq!(act("start", VIEWER, json!({})).await.0, forbidden);
    // Not while git makes it, or when it was stopped in that.
    let (status, told) = act("start", STRANGER, json!({})).await;
    assert_eq!(status, conflict, "{told}");
    w.store.open_worktree(known.id, &details).await.unwrap();
    assert_eq!(
        act("repair", STRANGER, json!({})).await.0,
        StatusCode::NOT_FOUND
    );
    let (status, told) = act("start", STRANGER, json!({})).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(told["operation"]["stdoutExcerpt"], "ready Build it\n");
    assert_eq!(
        (state(&told, "web"), state(&told, "idle")),
        (json!("running"), json!("running"))
    );
    assert_eq!(told["workspace"]["config"]["desiredState"], "running");
    // All of them run, so nothing is made ready again.
    assert_eq!(act("start", STRANGER, json!({})).await.0, ok);
    assert_eq!(ran(), "once\n");
    let (status, told) = act(
        "run",
        STRANGER,
        json!({ "workspaceCommandId": "job:where" }),
    )
    .await;
    assert_eq!(status, ok, "{told}");
    let here = format!("{}\n", folder.display());
    assert_eq!(told["operation"]["stdoutExcerpt"], here);
    // The project's own workspace runs none of it.
    let of_project = w.store.workspace_services(w.company, workspace).await;
    assert!(of_project.unwrap().is_empty());
    let wanted = w.store.workspaces_with_wanted_services().await.unwrap();
    let wanted: Vec<Uuid> = wanted.iter().map(|site| site.id()).collect();
    assert_eq!(wanted, [known.id]);

    // Its task does not go while they run, as nobody could stop them then.
    let gone = async || {
        w.send("DELETE", &format!("/api/issues/{task}"), OWNER, None)
            .await
    };
    let (status, told) = gone().await;
    assert_eq!(status, conflict, "{told}");

    // They come back with the server, but not without what has to run
    // first, nor on a branch nobody agreed to.
    let tree = ServiceSite::Task {
        company_id: w.company,
        workspace_id: known.id,
    };
    let live = async || w.store.live_workspace_services().await.unwrap().len();
    let mut times = 1;
    for (sql, back) in [
        (
            "UPDATE issues SET workspace_refs_unconfirmed = 1 WHERE id = ?",
            0,
        ),
        (
            "UPDATE issues SET workspace_refs_unconfirmed = 0 WHERE id = ?",
            2,
        ),
    ] {
        stop_all(&w.store, tree).await.unwrap();
        w.run(sql, task).await;
        start_wanted(server.clone()).await;
        assert_eq!(live().await, back);
        times += usize::from(back > 0);
        assert_eq!(ran(), "once\n".repeat(times));
    }
    // What the project says now counts when the last run was given nothing.
    let set = "UPDATE execution_workspaces SET metadata_json = json_set(metadata_json, \
               '$.config.runtimeProvisionCommand', ?1) WHERE id = ?2";
    let id = known.id.to_string();
    w.exec(set, &["", &id]).await;
    let policy = json!({ "enabled": true, "workspaceStrategy": {
        "type": "git_worktree", "runtimeProvisionCommand": "echo why >&2; exit 3",
    } });
    let store = &w.store;
    let saved = store.set_project_execution_policy(w.company, site, &policy);
    saved.await.unwrap();
    stop_all(&w.store, tree).await.unwrap();
    start_wanted(server.clone()).await;
    assert_eq!(live().await, 0);
    let (status, told) = act("start", STRANGER, json!({})).await;
    assert!(status.is_client_error(), "{told}");
    let said = told.to_string();
    assert!(
        said.contains("exit code 3") && said.contains("why"),
        "{told}"
    );
    assert_eq!(live().await, 0);
    w.exec(set, &["echo once >> before", &id]).await;
    assert_eq!(act("start", STRANGER, json!({})).await.0, ok);
    times += 1;

    // Nobody outside a private task gets there.
    w.run(
        "UPDATE issues SET visibility = 'private', privacy_root_issue_id = id WHERE id = ?",
        task,
    )
    .await;
    for action in ["start", "stop", "run"] {
        assert_eq!(
            act(action, STRANGER, json!({})).await.0,
            StatusCode::NOT_FOUND
        );
    }
    w.run(
        "UPDATE issues SET visibility = 'open', privacy_root_issue_id = NULL WHERE id = ?",
        task,
    )
    .await;

    // What is said for this one alone wins, for who may name commands.
    w.plain_member().await;
    w.exec(
        "INSERT INTO principal_permission_grants (id, company_id, principal_type, principal_id, \
         permission_key, created_at, updated_at) SELECT 'p', ?1, 'user', id, 'tasks:assign', \
         ?2, ?2 FROM \"user\" WHERE email = 'plain@example.test'",
        &[&w.company.to_string(), STAMP],
    )
    .await;
    let bye = repository.join("bye");
    let idle = json!({ "name": "idle", "kind": "service", "command": "exec sleep 120" });
    let own = json!({
        "teardownCommand": format!("echo own > '{}'", bye.display()),
        "workspaceRuntime": { "commands": [idle] },
    });
    let set = async |key: &str, body: Value| w.send("PATCH", &base, key, Some(body)).await;
    let invalid = StatusCode::UNPROCESSABLE_ENTITY;
    for (key, body, expected) in [
        (PLAIN, json!({ "config": own }), forbidden),
        (AGENT, json!({ "config": own }), forbidden),
        (PLAIN, json!({ "name": "Mine", "config": {} }), ok),
        (
            STRANGER,
            json!({ "config": { "environmentId": "x" } }),
            invalid,
        ),
        (
            STRANGER,
            json!({ "config": { "workspaceRuntime": "x" } }),
            invalid,
        ),
        (
            STRANGER,
            json!({ "config": own, "status": "archived" }),
            invalid,
        ),
    ] {
        let (status, told) = set(key, body.clone()).await;
        assert_eq!(status, expected, "{key} {body} {told}");
    }
    let (status, told) = set(STRANGER, json!({ "config": own })).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(told["config"]["teardownCommand"], own["teardownCommand"]);
    assert_eq!(told["config"]["serviceStates"], json!({ "0": "running" }));
    assert!(told["metadata"]["ownConfig"].is_null(), "{told}");
    let web = json!({ "workspaceCommandId": "service:web" });
    assert_eq!(act("start", STRANGER, web).await.0, StatusCode::NOT_FOUND);
    // A run does not write over it.
    let of_project = WorktreeCommands::default();
    let known = w.store.worktree_of_task(&owner).await.unwrap().unwrap();
    assert_eq!(
        known.own.or(&of_project).teardown,
        own["teardownCommand"].as_str().map(str::to_owned)
    );
    let back = json!({ "config": { "workspaceRuntime": null } });
    let (status, told) = set(STRANGER, back).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(
        told["runtimeServices"].as_array().unwrap().len(),
        2,
        "{told}"
    );

    // An agent only for its own work, and not while that of another one goes
    // on there.
    let one = || json!({ "workspaceCommandId": "service:idle" });
    assert_eq!(act("restart", AGENT, one()).await.0, forbidden);
    let assign = "UPDATE issues SET assignee_agent_id = ? WHERE id = ?";
    w.exec(assign, &[&w.agent.to_string(), &task.to_string()])
        .await;
    let (status, told) = act("restart", AGENT, one()).await;
    assert_eq!(status, ok, "{told}");
    let owner = "SELECT owner_key FROM execution_workspace_runtime_leases";
    let owner: String = sqlx::query_scalar(owner)
        .fetch_one(w.store.pool())
        .await
        .unwrap();
    assert_eq!(owner, format!("issue:{task}"));
    let other = w.task("Other", Some(site)).await;
    let holds = "UPDATE execution_workspace_runtime_leases SET owner_key = 'issue:' || ?";
    w.run(holds, other).await;
    let (status, told) = act("stop", AGENT, one()).await;
    assert_eq!(status, conflict, "{told}");
    assert_eq!(act("start", STRANGER, one()).await.0, ok);
    // Not for ever.
    let long_ago = "UPDATE execution_workspace_runtime_leases SET expires_at = ?";
    w.exec(long_ago, &[STAMP]).await;
    assert_eq!(act("start", AGENT, one()).await.0, ok);
    w.run(holds, other).await;
    // An agent whose work is not trusted controls nothing.
    let low = json!({ "authorizationPolicy": { "trustPreset": "low_trust_review" } });
    let trust = "UPDATE agents SET permissions = ?1 WHERE id = ?2";
    let agent = w.agent.to_string();
    let before = "SELECT permissions FROM agents WHERE id = ?";
    let before: Option<String> = sqlx::query_scalar(before)
        .bind(&agent)
        .fetch_one(w.store.pool())
        .await
        .unwrap();
    w.exec(trust, &[&low.to_string(), &agent]).await;
    assert_eq!(act("stop", AGENT, one()).await.0, forbidden);
    w.exec(trust, &[before.as_deref().unwrap_or("{}"), &agent])
        .await;
    w.run("UPDATE issues SET status = 'done' WHERE id = ?", other)
        .await;
    let (status, told) = act("stop", AGENT, one()).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(
        (state(&told, "web"), state(&told, "idle")),
        (json!("running"), json!("stopped"))
    );

    // Nothing starts on a branch nobody agreed to; what runs can be stopped.
    let named = "UPDATE issues SET workspace_refs_unconfirmed = 1 WHERE id = ?";
    w.run(named, task).await;
    assert_eq!(act("start", STRANGER, one()).await.0, conflict);
    let run = json!({ "workspaceCommandId": "job:where" });
    assert_eq!(act("run", STRANGER, run).await.0, conflict);
    let web = json!({ "workspaceCommandId": "service:web" });
    assert_eq!(act("stop", STRANGER, web).await.0, ok);
    let agreed = "UPDATE issues SET workspace_refs_unconfirmed = 0 WHERE id = ?";
    w.run(agreed, task).await;
    assert_eq!(act("start", STRANGER, json!({})).await.0, ok);
    assert_eq!(ran(), "once\n".repeat(times + 2));

    // Which branch it is on is put right by people, and not while something
    // runs there.
    let correct = async |key: &str, body: Value| {
        let path = format!("{base}/reconcile-branch");
        w.send("POST", &path, key, Some(body)).await
    };
    let forward = || json!({ "mode": "forward" });
    let restore = || json!({ "mode": "quarantine_restore", "reason": "Wrong branch" });
    assert_eq!(correct(AGENT, forward()).await.0, forbidden);
    assert_eq!(correct(VIEWER, forward()).await.0, forbidden);
    assert_eq!(correct(STRANGER, forward()).await.0, conflict);
    assert_eq!(act("stop", STRANGER, json!({})).await.0, ok);
    let invalid = StatusCode::UNPROCESSABLE_ENTITY;
    for body in [
        json!({ "mode": "override" }),
        json!({ "mode": "forward", "reason": " " }),
        json!({ "mode": "other" }),
        // It is on the right one.
        restore(),
    ] {
        let (status, told) = correct(STRANGER, body.clone()).await;
        assert_eq!(status, invalid, "{body} {told}");
    }
    let git = |args: &[&str]| -> String {
        let mut git = std::process::Command::new("git");
        git.args(["-c", "user.name=T", "-c", "user.email=t@example.test"]);
        let done = git.args(args).current_dir(&folder).output().unwrap();
        let why = String::from_utf8_lossy(&done.stderr);
        assert!(done.status.success(), "{args:?} {why}");
        String::from_utf8_lossy(&done.stdout).trim().to_owned()
    };
    git(&["checkout", "-q", "-b", "side"]);
    std::fs::write(folder.join("mine"), "work").unwrap();
    let (status, told) = correct(STRANGER, forward()).await;
    assert_eq!(status, invalid, "{told}");
    assert_eq!(told["details"]["inspection"]["cleanliness"], "dirty");
    let (status, told) = correct(STRANGER, restore()).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(git(&["symbolic-ref", "--short", "HEAD"]), "one");
    assert!(!folder.join("mine").exists());
    let rescue = told["rescueRef"]["branchName"].as_str().unwrap();
    assert_eq!(git(&["show", &format!("{rescue}:mine")]), "work");
    assert_eq!(told["workspace"]["branchName"], "one");
    // One with other commits only when somebody says why.
    git(&["commit", "-q", "--allow-empty", "-m", "two"]);
    git(&["checkout", "-q", "side"]);
    assert_eq!(correct(STRANGER, forward()).await.0, invalid);
    // One that is gone, or that it has all of, needs no reason.
    git(&["checkout", "-q", "-b", "next"]);
    git(&["branch", "-q", "-D", "one"]);
    let (status, told) = correct(STRANGER, forward()).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(told["inspection"]["fromBranchRefStatus"], "missing");
    git(&["branch", "-q", "one", "HEAD"]);
    git(&["checkout", "-q", "one"]);
    let (status, told) = correct(STRANGER, forward()).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(told["inspection"]["ancestryVerdict"], "ancestor");
    git(&["commit", "-q", "--allow-empty", "-m", "three"]);
    git(&["checkout", "-q", "side"]);
    // Not while a run works there.
    let busy = w.run_on(task).await;
    let set = "UPDATE heartbeat_runs SET status = 'running' WHERE id = ?";
    w.run(set, busy).await;
    let forced = json!({ "mode": "override", "reason": "We go on there" });
    assert_eq!(correct(STRANGER, forced.clone()).await.0, conflict);
    let set = "UPDATE heartbeat_runs SET status = 'failed' WHERE id = ?";
    w.run(set, busy).await;
    let (status, told) = correct(STRANGER, forced).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(told["inspection"]["ancestryVerdict"], "diverged");
    assert_eq!(told["workspace"]["branchName"], "side");
    assert_eq!(told["workspace"]["metadata"]["createdByRuntime"], false);
    let said = "SELECT body FROM issue_comments WHERE issue_id = ? ORDER BY created_at, id";
    let said: Vec<String> = sqlx::query_scalar(said)
        .bind(task.to_string())
        .fetch_all(w.store.pool())
        .await
        .unwrap();
    assert_eq!(said.len(), 4, "{said:?}");
    assert!(said[0].contains("paperclip/rescue/") && said[3].contains("We go on there"));
    assert_eq!(act("start", STRANGER, json!({})).await.0, ok);

    // Closing it ends them first.
    w.run("UPDATE issues SET status = 'done' WHERE id = ?", task)
        .await;
    let (_, told) = w
        .send("GET", &format!("{base}/close-readiness"), STRANGER, None)
        .await;
    let actions = told["plannedActions"].as_array().unwrap();
    let stops = |one: &Value| one["kind"] == "stop_runtime_services";
    assert!(actions.iter().any(stops), "{told}");
    let archive = Some(json!({ "status": "archived" }));
    let (status, told) = w.send("PATCH", &base, STRANGER, archive).await;
    assert_eq!(status, ok, "{told}");
    assert!(!folder.exists());
    assert_eq!(std::fs::read_to_string(&bye).unwrap(), "own\n");
    assert!(w.store.live_workspace_services().await.unwrap().is_empty());
    let left = "SELECT COUNT(*) FROM execution_workspace_runtime_leases";
    let left: i64 = sqlx::query_scalar(left)
        .fetch_one(w.store.pool())
        .await
        .unwrap();
    assert_eq!(left, 0);
    assert_eq!(act("start", STRANGER, json!({})).await.0, conflict);
    let (status, told) = gone().await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{told}");
    for folder in [repository, home] {
        let _ = std::fs::remove_dir_all(&folder);
    }
}

/// What a project sets up for the runs of its tasks is there when one begins,
/// and goes when nobody needs it any more.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_gets_the_services_of_its_project() {
    use paperclip_db::project_workspaces::{WorkspaceChange, WorkspacePlace};
    use paperclip_domain::HeartbeatRunStatus;
    use paperclip_server::services::{heartbeat, run_services, workspace_services};
    use tokio_util::sync::CancellationToken;

    let w = World::new().await;
    let site = w.store.create_project(w.company, None, "Site", None).await;
    let site = site.unwrap().id;
    let place = WorkspacePlace {
        company_id: w.company,
        project_id: site,
        may_name_folder: true,
    };
    let [repository, home] = std::array::from_fn(|_| work_folder().canonicalize().unwrap());
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["commit", "-q", "--allow-empty", "-m", "one"],
    ] {
        let done = std::process::Command::new("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.test"])
            .args(args)
            .current_dir(&repository)
            .status();
        assert!(done.unwrap().success());
    }
    let new = WorkspaceChange {
        cwd: Some(Some(repository.to_string_lossy().into_owned())),
        ..WorkspaceChange::default()
    };
    w.store.create_project_workspace(place, &new).await.unwrap();
    let settings = "/api/instance/settings/experimental";
    let on = json!({ "enableIsolatedWorkspaces": true });
    let (status, told) = w.send("PATCH", settings, ADMIN, Some(on)).await;
    assert_eq!(status, StatusCode::OK, "{told}");

    let marker = home.join("found");
    let script = "printf '%s\\n%s' \"$PAPERCLIP_RUNTIME_PRIMARY_URL\" \
                  \"$PAPERCLIP_RUNTIME_SERVICES_JSON\" > \"$0\"";
    let config = json!({
        "command": "sh",
        "args": ["-c", script, marker.to_string_lossy()],
        "env": { "PAPERCLIP_RUNTIME_PRIMARY_URL": "spoofed" },
    });
    let set = "UPDATE agents SET adapter_config = ? WHERE id = ?";
    w.exec(set, &[&config.to_string(), &w.agent.to_string()])
        .await;
    let registry = paperclip_adapters::Registry::new();
    let task = w.task("Build it", Some(site)).await;
    let assigned = "UPDATE issues SET assignee_agent_id = ? WHERE id = ?";
    w.exec(assigned, &[&w.agent.to_string(), &task.to_string()])
        .await;
    // The address and the services a run is told of.
    let work = async || -> Result<(String, Value), String> {
        w.lets_time_pass().await;
        let _ = std::fs::remove_file(&marker);
        let payload = json!({ "issueId": task });
        let woken = w.store.enqueue_wakeup(
            w.company,
            w.agent,
            Some(task),
            "on_demand",
            None,
            &payload,
            None,
            None,
            None,
        );
        woken.await.unwrap();
        let never = CancellationToken::new();
        let host = RunHost::at(&home);
        let home = Some(&host);
        let done = heartbeat::run_once_with_shutdown(
            &w.store, &registry, w.agent, None, None, home, &never,
        );
        let run = done.await.unwrap().unwrap().run;
        if run.status == HeartbeatRunStatus::Failed {
            assert!(!marker.exists());
            return Err(run.error.unwrap_or_default());
        }
        let found = std::fs::read_to_string(&marker).unwrap();
        let (url, services) = found.split_once('\n').unwrap();
        let services = serde_json::from_str(services).unwrap_or_default();
        Ok((url.to_owned(), services))
    };
    let policy = async |mode: &str, services: Value| {
        let policy = json!({
            "enabled": true, "defaultMode": mode, "workspaceRuntime": { "services": services },
        });
        let store = &w.store;
        let set = store.set_project_execution_policy(w.company, site, &policy);
        set.await.unwrap();
    };
    let live = async || -> Vec<String> {
        let all = w.store.live_workspace_services().await.unwrap();
        all.into_iter().map(|service| service.name).collect()
    };
    let reused = |services: &Value| -> Vec<(String, bool)> {
        let all = services.as_array().unwrap().iter();
        all.map(|one| {
            let name = one["serviceName"].as_str().unwrap().to_owned();
            (name, one["reused"] == true)
        })
        .collect()
    };
    let both = json!([
        {
            "name": "web", "command": "exec timeout 300 sleep 200", "port": { "type": "auto" },
            "expose": { "type": "url", "urlTemplate": "http://127.0.0.1:{{port}}/" },
            "stopPolicy": { "type": "idle_timeout", "idleSeconds": 3600 },
        },
        { "name": "once", "command": "exec timeout 300 sleep 200", "lifecycle": "ephemeral" },
    ]);

    // Not in the folder that others work in as well.
    policy("shared_workspace", both.clone()).await;
    let said = work().await.unwrap_err();
    assert!(said.contains("in a shared folder"), "{said}");

    policy("isolated_workspace", both.clone()).await;
    let (url, services) = work().await.unwrap();
    assert!(url.starts_with("http://127.0.0.1:"), "{url}");
    let expected = |web: bool| [("web".to_owned(), web), ("once".to_owned(), false)];
    assert_eq!(reused(&services), expected(false));
    // What is for one run went with it.
    assert_eq!(live().await, ["web"]);
    let told = w.store.list_comments(task).await.unwrap();
    let told = json!(told).to_string();
    assert!(told.contains("## Workspace Ready"), "{told}");
    assert!(told.contains(&url), "{told}");
    let (again, services) = work().await.unwrap();
    assert_eq!(again, url);
    assert_eq!(reused(&services), expected(true));

    // One nobody uses goes after the time it is given, not while a run is
    // there.
    run_services::release(&w.store, None).await;
    assert_eq!(live().await, ["web"]);
    let ended = "UPDATE heartbeat_runs SET finished_at = ? WHERE finished_at IS NOT NULL";
    w.exec(ended, &[STAMP]).await;
    let run = w.run_on(task).await;
    let begun = "UPDATE heartbeat_runs SET status = 'running' WHERE id = ?";
    w.run(begun, run).await;
    run_services::release(&w.store, None).await;
    assert_eq!(live().await, ["web"]);
    let over = "UPDATE heartbeat_runs SET status = 'succeeded' WHERE id = ?";
    w.run(over, run).await;
    run_services::release(&w.store, None).await;
    assert!(live().await.is_empty());

    // A run does not begin without them, and does not tell what they wrote.
    let bad = json!([{ "name": "bad", "command": "echo hidden-word; exit 3" }]);
    policy("isolated_workspace", bad).await;
    let said = work().await.unwrap_err();
    assert!(
        said.contains("\"bad\"") && !said.contains("hidden-word"),
        "{said}"
    );
    // Nor on a branch that nobody agreed to who may name commands.
    policy("isolated_workspace", both.clone()).await;
    let named = "UPDATE issues SET workspace_refs_unconfirmed = 1 WHERE id = ?";
    w.run(named, task).await;
    let said = work().await.unwrap_err();
    assert!(said.contains("may configure agents"), "{said}");
    let agreed = "UPDATE issues SET workspace_refs_unconfirmed = 0 WHERE id = ?";
    w.run(agreed, task).await;
    assert!(live().await.is_empty());

    // What somebody said for this workspace alone counts, until it is taken
    // back.
    let sql = "SELECT execution_workspace_id FROM issues WHERE id = ?";
    let tree: String = sqlx::query_scalar(sql)
        .bind(task.to_string())
        .fetch_one(w.store.pool())
        .await
        .unwrap();
    let tree = format!("/api/execution-workspaces/{tree}");
    for (own, count) in [(json!({ "services": [] }), 0), (Value::Null, 2)] {
        let body = Some(json!({ "config": { "workspaceRuntime": own } }));
        let (status, told) = w.send("PATCH", &tree, STRANGER, body).await;
        assert_eq!(status, StatusCode::OK, "{told}");
        let (url, services) = work().await.unwrap();
        let all = services.as_array().map_or(0, Vec::len);
        assert_eq!((all, url.is_empty()), (count, count == 0), "{services}");
    }
    // What an agent stops is stopped for its own run only.
    let run = w.run_on(task).await;
    let (router, token) = w.run_token(run).await;
    let by_run = World {
        router,
        store: w.store.clone(),
        ..w
    };
    for (action, there) in [("start", true), ("stop", false)] {
        let path = format!("{tree}/runtime-services/{action}");
        let web = Some(json!({ "workspaceCommandId": "service:web" }));
        let (status, told) = by_run.send("POST", &path, &token, web).await;
        assert_eq!(status, StatusCode::OK, "{action} {told}");
        assert_eq!(live().await.contains(&"web".to_owned()), there, "{action}");
    }
    w.run(over, run).await;
    let (_, services) = work().await.unwrap();
    assert_eq!(reused(&services), expected(false));
    // What people start is theirs: a run works with it and leaves it, also
    // with a stop policy that is new. What the project adds later runs too.
    w.exec(ended, &[STAMP]).await;
    run_services::release(&w.store, None).await;
    assert!(live().await.is_empty());
    let start = format!("{tree}/runtime-services/start");
    let web = Some(json!({ "workspaceCommandId": "service:web" }));
    let (status, told) = w.send("POST", &start, STRANGER, web).await;
    assert_eq!(status, StatusCode::OK, "{told}");
    let one = |name: &str, more: Value| {
        let mut one = json!({ "name": name, "command": "exec timeout 300 sleep 200" });
        let more = more.as_object().cloned().unwrap_or_default();
        one.as_object_mut().unwrap().extend(more);
        one
    };
    let mut web = both[0].clone();
    web["stopPolicy"] = json!({ "type": "on_run_finish" });
    let more = json!([
        web,
        one(
            "later",
            json!({ "stopPolicy": { "type": "on_run_finish" } })
        ),
        one("stays", json!({})),
        one("off", json!({ "disabledReason": "broken" })),
    ]);
    policy("isolated_workspace", more).await;
    let (_, services) = work().await.unwrap();
    let expected = [("web", true), ("later", false), ("stays", false)];
    assert_eq!(
        reused(&services),
        expected.map(|(name, reused)| (name.to_owned(), reused))
    );
    let mut left = live().await;
    left.sort();
    assert_eq!(left, ["stays", "web"]);
    // What a run got is not what people want: the server does not start it.
    let paths = home.clone();
    let config = Config::from_getter(|key| {
        (key == "PAPERCLIP_HOME").then(|| paths.to_string_lossy().into_owned())
    });
    let state = AppState::new(w.store.clone(), config.unwrap());
    workspace_services::start_wanted(state.clone()).await;
    let mut left = live().await;
    left.sort();
    assert_eq!(left, ["stays", "web"]);
    // The policy that is new counts for one that runs for the runs, and what
    // is not set up any more goes.
    let ends = json!([one(
        "stays",
        json!({ "stopPolicy": { "type": "on_run_finish" } })
    )]);
    policy("isolated_workspace", ends).await;
    let (_, services) = work().await.unwrap();
    assert_eq!(reused(&services), [("stays".to_owned(), true)]);
    assert_eq!(live().await, ["web"]);
    // Nor when the project sets up none any more, which ends what was there
    // for its runs.
    policy("isolated_workspace", json!([one("stays", json!({}))])).await;
    work().await.unwrap();
    let mut left = live().await;
    left.sort();
    assert_eq!(left, ["stays", "web"]);
    let none = json!({ "enabled": true, "defaultMode": "isolated_workspace" });
    let set = w.store.set_project_execution_policy(w.company, site, &none);
    set.await.unwrap();
    assert_eq!(work().await.unwrap().0, "");
    workspace_services::start_wanted(state).await;
    assert_eq!(live().await, ["web"]);
    let stop = format!("{tree}/runtime-services/stop");
    let (status, told) = w.send("POST", &stop, STRANGER, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{told}");
    assert!(live().await.is_empty());
    // An agent whose work is not trusted gets none.
    policy("isolated_workspace", both.clone()).await;
    let low = json!({ "authorizationPolicy": { "trustPreset": "low_trust_review" } });
    let set = "UPDATE agents SET permissions = ? WHERE id = ?";
    w.exec(set, &[&low.to_string(), &w.agent.to_string()]).await;
    assert!(work().await.is_err());

    w.exec(ended, &[STAMP]).await;
    run_services::release(&w.store, None).await;
    assert!(live().await.is_empty());
    for folder in [repository, home] {
        let _ = std::fs::remove_dir_all(&folder);
    }
}

/// Somebody chooses where a task is worked on: who may, when it takes effect,
/// and what becomes of it when the right to it is gone.
#[cfg(unix)]
#[tokio::test]
async fn a_task_is_worked_on_where_somebody_chose() {
    use paperclip_db::project_workspaces::{WorkspaceChange, WorkspacePlace};
    use paperclip_domain::HeartbeatRunStatus;
    use paperclip_server::services::heartbeat;
    use tokio_util::sync::CancellationToken;

    let w = World::new().await;
    w.plain_member().await;
    let home = work_folder().canonicalize().unwrap();
    // A project with one workspace, which is a repository.
    let project = async |name: &str| {
        let made = w.store.create_project(w.company, None, name, None).await;
        let id = made.unwrap().id;
        let folder = work_folder().canonicalize().unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["commit", "-q", "--allow-empty", "-m", "one"],
        ] {
            let done = std::process::Command::new("git")
                .args(["-c", "user.name=T", "-c", "user.email=t@example.test"])
                .args(args)
                .current_dir(&folder)
                .status();
            assert!(done.unwrap().success());
        }
        let place = WorkspacePlace {
            company_id: w.company,
            project_id: id,
            may_name_folder: true,
        };
        let new = WorkspaceChange {
            cwd: Some(Some(folder.to_string_lossy().into_owned())),
            ..WorkspaceChange::default()
        };
        let made = w.store.create_project_workspace(place, &new).await.unwrap();
        let workspace: Uuid = made["id"].as_str().unwrap().parse().unwrap();
        (id, workspace, folder)
    };
    let (site, _, own) = project("Site").await;
    let (other, source, elsewhere) = project("Other").await;
    let (vault, hidden, secret) = project("Hidden").await;
    let close = "UPDATE projects SET visibility = 'private' WHERE id = ?";
    let open = "UPDATE projects SET visibility = 'open' WHERE id = ?";
    w.run(close, vault).await;

    let marker = home.join("found");
    let config = json!({
        "command": "sh", "args": ["-c", "pwd -P > \"$0\"", marker.to_string_lossy()],
        "cwd": home.to_string_lossy(),
    });
    let set = "UPDATE agents SET adapter_config = ? WHERE id = ?";
    w.exec(set, &[&config.to_string(), &w.agent.to_string()])
        .await;
    let registry = paperclip_adapters::Registry::new();
    let task = w.task("Build it", Some(site)).await;
    let assigned = "UPDATE issues SET assignee_agent_id = ? WHERE id = ?";
    w.exec(assigned, &[&w.agent.to_string(), &task.to_string()])
        .await;
    // The folder a run of the task works in.
    let work = async || -> Result<std::path::PathBuf, String> {
        w.lets_time_pass().await;
        let _ = std::fs::remove_file(&marker);
        let payload = json!({ "issueId": task });
        let woken = w.store.enqueue_wakeup(
            w.company,
            w.agent,
            Some(task),
            "on_demand",
            None,
            &payload,
            None,
            None,
            None,
        );
        woken.await.unwrap();
        let never = CancellationToken::new();
        let host = RunHost::at(&home);
        let done = heartbeat::run_once_with_shutdown(
            &w.store,
            &registry,
            w.agent,
            None,
            None,
            Some(&host),
            &never,
        );
        let run = done.await.unwrap().unwrap().run;
        if run.status == HeartbeatRunStatus::Failed {
            assert!(!marker.exists());
            return Err(run.error.unwrap_or_default());
        }
        let found = std::fs::read_to_string(&marker).unwrap();
        Ok(found.trim_end().into())
    };
    let path = format!("/api/issues/{task}/workspace");
    let look = async || {
        let (status, told) = w.send("GET", &path, STRANGER, None).await;
        assert_eq!(status, StatusCode::OK, "{told}");
        told
    };
    let ask = |selection: &Value, revision: i64, name: &str| json!({ "selection": selection, "expectedBindingRevision": revision, "requestKey": name });
    let of = |workspace: Uuid, mode: &str| json!({ "kind": "configured_source", "projectWorkspaceId": workspace, "mode": mode });
    // By the revision as it is, with a key of its own.
    let choose = async |key: &str, selection: Value| {
        let revision = look().await["bindingRevision"].as_i64().unwrap();
        let body = ask(&selection, revision, &Uuid::now_v7().to_string());
        w.send("PUT", &path, key, Some(body)).await
    };
    let (ok, forbidden, missing) = (StatusCode::OK, StatusCode::FORBIDDEN, StatusCode::NOT_FOUND);
    let (conflict, wrong) = (StatusCode::CONFLICT, StatusCode::UNPROCESSABLE_ENTITY);

    let told = look().await;
    assert_eq!(told["bindingRevision"], 0, "{told}");
    assert_eq!(told["selection"], Value::Null, "{told}");
    assert_eq!(work().await.unwrap(), own);

    let there = of(source, "shared");
    let apart = of(source, "managed_isolated");
    let existing = json!({ "kind": "existing", "workspaceId": source });
    let directory = json!({ "kind": "task_directory" });
    for (key, selection, expected) in [
        (VIEWER, &there, forbidden),
        // An agent without a run of this task.
        (AGENT, &there, forbidden),
        // It is no working copy of a task.
        (STRANGER, &existing, missing),
        // The installation does not make any yet.
        (STRANGER, &apart, wrong),
        // One that is hidden is like one that is not there.
        (STRANGER, &of(hidden, "shared"), missing),
        (STRANGER, &of(Uuid::now_v7(), "shared"), missing),
        (STRANGER, &json!({ "kind": "elsewhere" }), wrong),
    ] {
        let (status, told) = choose(key, selection.clone()).await;
        assert_eq!(status, expected, "{key} {selection} {told}");
    }
    assert_eq!(look().await["bindingRevision"], 0);

    // It waits for the next run, and the same request is not another one.
    let first = ask(&there, 0, "first");
    for _ in 0..2 {
        let (status, told) = w.send("PUT", &path, STRANGER, Some(first.clone())).await;
        assert_eq!(status, ok, "{told}");
        let expected = json!({ "kind": "scheduled", "applies": "next_normal_admission",
            "bindingRevision": 1 });
        assert_eq!(told, expected);
    }
    for body in [
        ask(&directory, 0, "first"),
        ask(&there, 1, "first"),
        ask(&there, 0, "second"),
    ] {
        let (status, told) = w.send("PUT", &path, STRANGER, Some(body)).await;
        assert_eq!(status, conflict, "{told}");
    }
    let told = look().await;
    assert_eq!(told["selection"], Value::Null, "{told}");
    assert_eq!(told["pendingSelection"]["intent"]["selection"], there);
    // Not while another run of the task works.
    let run = w.run_on(task).await;
    w.run(
        "UPDATE heartbeat_runs SET status = 'running' WHERE id = ?",
        run,
    )
    .await;
    let saved = w.store.task_workspace(task).await.unwrap();
    let late = w
        .store
        .take_over_selection(w.company, task, Uuid::now_v7(), &saved);
    assert!(late.await.is_err());
    w.run(
        "UPDATE heartbeat_runs SET status = 'succeeded' WHERE id = ?",
        run,
    )
    .await;

    // The right to it is asked when a run takes it over, and by each run.
    w.run(close, other).await;
    let said = work().await.unwrap_err();
    assert!(said.contains("Choose another one"), "{said}");
    assert!(!look().await["pendingSelection"].is_null());
    w.run(open, other).await;
    assert_eq!(work().await.unwrap(), elsewhere);
    let told = look().await;
    assert_eq!(told["selection"]["selection"], there, "{told}");
    assert_eq!(told["pendingSelection"], Value::Null, "{told}");
    assert_eq!(told["bindingRevision"], 2, "{told}");
    let (_, told) = w.send("PUT", &path, STRANGER, Some(first)).await;
    assert_eq!(told, json!({ "kind": "applied", "bindingRevision": 2 }));
    w.run(close, other).await;
    assert!(work().await.is_err());
    w.run(open, other).await;
    let low = json!({ "authorizationPolicy": { "trustPreset": "low_trust_review" } });
    let trust = "UPDATE agents SET permissions = ? WHERE id = ?";
    let agent = w.agent.to_string();
    w.exec(trust, &[&low.to_string(), &agent]).await;
    assert!(work().await.is_err());
    w.exec(trust, &["{}", &agent]).await;
    assert_eq!(work().await.unwrap(), elsewhere);

    // One that is placed under it does not work there.
    let tasks = format!("/api/companies/{}/issues", w.company);
    let new = json!({ "title": "Part", "projectId": site, "parentId": task });
    let (status, part) = w.send("POST", &tasks, STRANGER, Some(new)).await;
    assert_eq!(status, StatusCode::CREATED, "{part}");
    assert_eq!(part["projectWorkspaceId"], Value::Null, "{part}");

    // In a working copy of its own there, which is the one it is tied to.
    let settings = "/api/instance/settings/experimental";
    let on = json!({ "enableIsolatedWorkspaces": true });
    let (status, told) = w.send("PATCH", settings, ADMIN, Some(on)).await;
    assert_eq!(status, ok, "{told}");
    let (status, told) = choose(STRANGER, apart.clone()).await;
    assert_eq!(status, ok, "{told}");
    let tree = work().await.unwrap();
    assert!(
        tree != elsewhere && tree.starts_with(&elsewhere),
        "{tree:?}"
    );
    let told = look().await;
    assert_eq!(told["workspace"]["projectId"], other.to_string(), "{told}");
    // It waits, takes over, and is tied to it.
    assert_eq!(told["bindingRevision"], 5, "{told}");
    assert_eq!(work().await.unwrap(), tree);
    // Who may not see it any more can still choose another one.
    w.run(close, other).await;
    let told = look().await;
    assert_eq!(told["workspace"], Value::Null, "{told}");
    assert_eq!(told["bindingRevision"], 5, "{told}");
    w.run(open, other).await;
    // Not in the shared folder when that is turned off.
    let off = json!({ "enableIsolatedWorkspaces": false });
    let (status, _) = w.send("PATCH", settings, ADMIN, Some(off)).await;
    assert_eq!(status, ok);
    let said = work().await.unwrap_err();
    assert!(said.contains("does not make any"), "{said}");

    // What somebody says in the settings of the task takes its place, and
    // the task is back in its project.
    let (status, told) = choose(STRANGER, directory.clone()).await;
    assert_eq!(status, ok, "{told}");
    let mode = json!({ "executionWorkspaceSettings": { "mode": "shared_workspace" } });
    let issue = format!("/api/issues/{task}");
    let (status, told) = w.send("PATCH", &issue, STRANGER, Some(mode)).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(told["workspaceSelection"], Value::Null, "{told}");
    assert_eq!(told["workspacePendingSelection"], Value::Null, "{told}");
    assert_eq!(told["projectWorkspaceId"], Value::Null, "{told}");
    assert_eq!(look().await["workspace"], Value::Null);
    assert_eq!(work().await.unwrap(), own);

    // Where commands of the project run, somebody chooses who may name them.
    let policy = json!({ "enabled": true, "defaultMode": "shared_workspace",
        "workspaceStrategy": { "type": "git_worktree", "provisionCommand": "true" } });
    let set = w
        .store
        .set_project_execution_policy(w.company, other, &policy);
    set.await.unwrap();
    let (status, told) = choose(PLAIN, there.clone()).await;
    assert_eq!(status, forbidden, "{told}");
    // An agent chooses for the task its run works on.
    let run = w.run_on(task).await;
    let (router, token) = w.run_token(run).await;
    let by_run = World {
        router,
        store: w.store.clone(),
        ..w
    };
    let part = format!("/api/issues/{}/workspace", part["id"].as_str().unwrap());
    let revision = look().await["bindingRevision"].as_i64().unwrap();
    for (path, selection, expected) in [
        (&part, &directory, forbidden),
        (&path, &there, forbidden),
        (&path, &directory, ok),
    ] {
        let revision = if path == &part { 0 } else { revision };
        let body = Some(ask(selection, revision, "by run"));
        let (status, told) = by_run.send("PUT", path, &token, body).await;
        assert_eq!(status, expected, "{path} {selection} {told}");
    }
    w.exec(trust, &[&low.to_string(), &agent]).await;
    let body = Some(ask(&directory, revision + 1, "low"));
    let (status, _) = by_run.send("PUT", &path, &token, body).await;
    assert_eq!(status, forbidden);
    w.exec(trust, &["{}", &agent]).await;
    w.run(
        "UPDATE heartbeat_runs SET status = 'succeeded' WHERE id = ?",
        run,
    )
    .await;
    // A folder of its own, also when one is set for the agent.
    let folder = home.join("run-folders/tasks").join(task.to_string());
    assert_eq!(work().await.unwrap(), folder);

    // Another mode of the same source is where its commands run.
    let (status, told) = choose(STRANGER, there.clone()).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(work().await.unwrap(), elsewhere);
    let on = json!({ "enableIsolatedWorkspaces": true });
    let (status, _) = w.send("PATCH", settings, ADMIN, Some(on)).await;
    assert_eq!(status, ok);
    for (selection, expected) in [(apart, forbidden), (there, ok)] {
        let (status, told) = choose(PLAIN, selection).await;
        assert_eq!(status, expected, "{told}");
    }
    // Nor in a project whose work is looked at first.
    for (policy, works) in [(low, false), (json!({}), true)] {
        let set = w
            .store
            .set_project_execution_policy(w.company, other, &policy);
        set.await.unwrap();
        let done = work().await;
        let why = done.as_ref().err().map_or("", String::as_str);
        assert_eq!(why.contains("may not work in it"), !works, "{done:?}");
        assert_eq!(done.is_ok_and(|at| at == elsewhere), works);
    }
    // One that is gone is not replaced by another one.
    w.run("DELETE FROM project_workspaces WHERE id = ?", source)
        .await;
    let said = work().await.unwrap_err();
    assert!(said.contains("not there any more"), "{said}");

    // Who sees the task and not its project is not told what was chosen.
    let grant = "INSERT INTO issue_access_grants (id, issue_id, subject_type, subject_id, \
         source, created_at) SELECT 'grant', ?, 'user', id, 'explicit', created_at \
         FROM \"user\" WHERE name = ?";
    w.exec(grant, &[&task.to_string(), STRANGER]).await;
    let feed = format!("{issue}/activity");
    for (seen, shut) in [(true, false), (false, true)] {
        if shut {
            w.run(close, site).await;
        }
        let (status, told) = w.send("GET", &feed, STRANGER, None).await;
        assert_eq!(status, ok, "{told}");
        let names = told.to_string().contains(&source.to_string());
        assert_eq!(names, seen, "{told}");
    }
    assert_eq!(look().await["selection"], Value::Null);
    let (_, told) = w.send("GET", &issue, STRANGER, None).await;
    assert_eq!(told["workspaceSelection"], Value::Null, "{told}");
    for folder in [own, elsewhere, secret, home] {
        let _ = std::fs::remove_dir_all(&folder);
    }
}

/// Several tasks work in the working copy of one of them.
#[cfg(unix)]
#[tokio::test]
async fn a_task_joins_the_working_copy_of_another() {
    use paperclip_db::project_workspaces::{WorkspaceChange, WorkspacePlace};
    use paperclip_db::workspace_choice::Entered;
    use paperclip_domain::HeartbeatRunStatus;
    use paperclip_server::services::heartbeat;
    use tokio_util::sync::CancellationToken;

    let w = World::new().await;
    w.plain_member().await;
    let site = w.store.create_project(w.company, None, "Site", None).await;
    let site = site.unwrap().id;
    let [repository, home] = std::array::from_fn(|_| work_folder().canonicalize().unwrap());
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["commit", "-q", "--allow-empty", "-m", "one"],
    ] {
        let done = std::process::Command::new("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.test"])
            .args(args)
            .current_dir(&repository)
            .status();
        assert!(done.unwrap().success());
    }
    let place = WorkspacePlace {
        company_id: w.company,
        project_id: site,
        may_name_folder: true,
    };
    let new = WorkspaceChange {
        cwd: Some(Some(repository.to_string_lossy().into_owned())),
        ..WorkspaceChange::default()
    };
    w.store.create_project_workspace(place, &new).await.unwrap();
    let settings = "/api/instance/settings/experimental";
    let on = json!({ "enableIsolatedWorkspaces": true });
    let (status, told) = w.send("PATCH", settings, ADMIN, Some(on)).await;
    let (ok, wrong) = (StatusCode::OK, StatusCode::UNPROCESSABLE_ENTITY);
    let (forbidden, missing) = (StatusCode::FORBIDDEN, StatusCode::NOT_FOUND);
    assert_eq!(status, ok, "{told}");
    let told_in = home.join("prepared");
    let command = format!("echo $PAPERCLIP_ISSUE_TITLE >> '{}'", told_in.display());
    let policy = async |command: Option<&str>| {
        let policy = json!({ "enabled": true, "defaultMode": "isolated_workspace",
            "workspaceStrategy": { "type": "git_worktree", "provisionCommand": command } });
        let set = w
            .store
            .set_project_execution_policy(w.company, site, &policy);
        set.await.unwrap();
    };
    policy(Some(&command)).await;

    let marker = home.join("found");
    let config = json!({
        "command": "sh", "args": ["-c", "pwd -P > \"$0\"", marker.to_string_lossy()],
    });
    let agent = w.agent.to_string();
    let set = "UPDATE agents SET adapter_config = ? WHERE id = ?";
    w.exec(set, &[&config.to_string(), &agent]).await;
    let registry = paperclip_adapters::Registry::new();
    let assigned = "UPDATE issues SET assignee_agent_id = ? WHERE id = ?";
    let work = async |task: Uuid| -> Result<String, String> {
        w.lets_time_pass().await;
        let _ = std::fs::remove_file(&marker);
        w.exec(assigned, &[&agent, &task.to_string()]).await;
        let payload = json!({ "issueId": task });
        let woken = w.store.enqueue_wakeup(
            w.company,
            w.agent,
            Some(task),
            "on_demand",
            None,
            &payload,
            None,
            None,
            None,
        );
        woken.await.unwrap();
        let never = CancellationToken::new();
        let host = RunHost::at(&home);
        let done = heartbeat::run_once_with_shutdown(
            &w.store,
            &registry,
            w.agent,
            None,
            None,
            Some(&host),
            &never,
        );
        let run = done.await.unwrap().unwrap().run;
        if run.status == HeartbeatRunStatus::Failed {
            assert!(!marker.exists());
            return Err(run.error.unwrap_or_default());
        }
        let found = std::fs::read_to_string(&marker).unwrap();
        Ok(found.trim_end().to_owned())
    };
    let tied = async |task: Uuid| w.store.task_workspace(task).await.unwrap().bound;
    let host = w.task("Host", Some(site)).await;
    let tree = work(host).await.unwrap();
    let shared = tied(host).await.unwrap();
    let choose = async |task: Uuid, key: &str, selection: Value| {
        let revision = w.store.task_workspace(task).await.unwrap().revision;
        let body = json!({ "selection": selection, "expectedBindingRevision": revision,
            "requestKey": Uuid::now_v7() });
        let path = format!("/api/issues/{task}/workspace");
        w.send("PUT", &path, key, Some(body)).await
    };
    let join = || json!({ "kind": "existing", "workspaceId": shared });

    // Who sees it all, and may name commands where some run.
    let guest = w.task("Guest", Some(site)).await;
    let (status, told) = choose(guest, PLAIN, join()).await;
    assert_eq!(status, forbidden, "{told}");
    let private =
        "UPDATE issues SET visibility = 'private', privacy_root_issue_id = id WHERE id = ?";
    let open = "UPDATE issues SET visibility = 'open', privacy_root_issue_id = NULL WHERE id = ?";
    w.run(private, host).await;
    let (status, told) = choose(guest, STRANGER, join()).await;
    assert_eq!(status, missing, "{told}");
    w.run(open, host).await;
    // Not one that would hide it from the others.
    let secret = w.task("Secret", Some(site)).await;
    w.run(private, secret).await;
    let (status, told) = choose(secret, OWNER, join()).await;
    assert_eq!(status, wrong, "{told}");
    // Nor one below it, once the host is open to more people.
    let child = "UPDATE issues SET privacy_parent_issue_id = ? WHERE id = ?";
    w.exec(child, &[&host.to_string(), &secret.to_string()])
        .await;
    for (sql, hides) in [(private, false), (open, true)] {
        w.run(sql, host).await;
        let found = w.store.shared_worktree(w.company, shared, secret).await;
        assert_eq!(found.unwrap().unwrap().hides, hides);
    }
    // Its own is not another one's.
    let (status, told) = choose(host, STRANGER, join()).await;
    assert_eq!(status, wrong, "{told}");

    let (status, told) = choose(guest, STRANGER, join()).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(work(guest).await.unwrap(), tree);
    assert_eq!(tied(guest).await, Some(shared));
    // It is prepared for each, and stays that of the task it was made for.
    assert_eq!(work(host).await.unwrap(), tree);
    assert_eq!(tied(host).await, Some(shared));
    assert_eq!(work(guest).await.unwrap(), tree);
    let prepared = std::fs::read_to_string(&told_in).unwrap();
    assert_eq!(prepared, "Host\nGuest\nHost\nGuest\n");
    // By agents whose work is trusted.
    let low = json!({ "authorizationPolicy": { "trustPreset": "low_trust_review",
        "trustBoundary": { "mode": "low_trust_review", "companyId": w.company, "rootIssueId": guest } } });
    let trust = "UPDATE agents SET permissions = ? WHERE id = ?";
    w.exec(trust, &[&low.to_string(), &agent]).await;
    let said = work(guest).await.unwrap_err();
    assert!(said.contains("may not work in it"), "{said}");
    w.exec(trust, &["{}", &agent]).await;

    // Further repositories are for all who work there.
    let repositories = |task: Uuid| format!("/api/issues/{task}/workspace/repositories");
    let body = json!({ "repository": { "kind": "url", "url": "https://github.com/acme/site" },
        "requestKey": "one" });
    let fresh = w.task("Fresh", Some(site)).await;
    let (status, told) = w
        .send("POST", &repositories(fresh), STRANGER, Some(body.clone()))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{told}");
    let (status, told) = w
        .send("POST", &repositories(host), STRANGER, Some(body))
        .await;
    assert_eq!(status, ok, "{told}");
    let asked = &told["repository"];
    assert_eq!(asked["executionWorkspaceId"], shared.to_string(), "{told}");
    let id = told["operationId"].as_str().unwrap();
    let path = format!("/api/issues/{guest}/workspace");
    let (_, told) = w.send("GET", &path, STRANGER, None).await;
    assert_eq!(told["repositories"][0]["id"], id, "{told}");
    let path = format!("{}/{id}", repositories(guest));
    let (status, told) = w.send("DELETE", &path, STRANGER, None).await;
    assert_eq!(status, ok, "{told}");

    // One run at a time.
    let [first, second] = [w.run_on(host).await, w.run_on(guest).await];
    let begun = "UPDATE heartbeat_runs SET status = 'running' WHERE id = ?";
    let over = "UPDATE heartbeat_runs SET status = 'succeeded' WHERE id = ?";
    w.run(begun, first).await;
    w.run(begun, second).await;
    for (run, expected) in [
        (first, Entered::Yes),
        (second, Entered::NotYet),
        (first, Entered::Yes),
    ] {
        let found = w.store.enter_worktree(w.company, shared, run).await;
        assert_eq!(found.unwrap(), expected);
    }
    // Nor while what it started has not ended. The next one stays queued.
    let ends = "UPDATE heartbeat_runs SET status = 'cancelled', tree_executor_boot_id = 'x' \
         WHERE id = ?";
    let ended = "UPDATE heartbeat_runs SET tree_executor_boot_id = NULL WHERE id = ?";
    w.run(ends, first).await;
    let found = w.store.enter_worktree(w.company, shared, second).await;
    assert_eq!(found.unwrap(), Entered::NotYet);
    w.run(over, second).await;
    let payload = json!({ "issueId": guest });
    let woken = w.store.enqueue_wakeup(
        w.company,
        w.agent,
        Some(guest),
        "on_demand",
        None,
        &payload,
        None,
        None,
        None,
    );
    woken.await.unwrap();
    assert!(w.store.claim_next_run(w.agent).await.unwrap().is_none());
    w.run(ended, first).await;
    let claimed = w.store.claim_next_run(w.agent).await.unwrap().unwrap();
    // It has its place from then on.
    let found = w.store.enter_worktree(w.company, shared, second).await;
    assert_eq!(found.unwrap(), Entered::NotYet);

    // It stays open until all of them are over.
    let finished = "UPDATE issues SET status = 'done' WHERE id = ?";
    w.run(finished, host).await;
    let path = format!("/api/execution-workspaces/{shared}");
    let archive = json!({ "status": "archived" });
    let (status, told) = w
        .send("PATCH", &path, STRANGER, Some(archive.clone()))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{told}");
    // Other settings take the task out of it again.
    let mode = json!({ "executionWorkspaceSettings": { "mode": "shared_workspace" } });
    let issue = format!("/api/issues/{guest}");
    let (status, told) = w.send("PATCH", &issue, STRANGER, Some(mode)).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(tied(guest).await, None);
    // Its run still works there.
    let (status, told) = w
        .send("PATCH", &path, STRANGER, Some(archive.clone()))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{told}");
    w.run(over, claimed.id).await;
    assert_eq!(work(guest).await.unwrap(), repository.to_string_lossy());
    // What was kept for a run that works elsewhere is free again.
    let kept = w.store.settle_in_worktree(claimed.id, None).await;
    kept.unwrap();
    w.run(begun, claimed.id).await;
    let found = w.store.enter_worktree(w.company, shared, second).await;
    assert_eq!(found.unwrap(), Entered::Yes);
    w.run(over, claimed.id).await;
    // One that was closed is not opened again by another task.
    let (status, told) = choose(guest, STRANGER, join()).await;
    assert_eq!(status, ok, "{told}");
    // One that joined and is deleted does not hide it.
    let short = w.task("Short", Some(site)).await;
    let (status, told) = choose(short, STRANGER, join()).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(work(short).await.unwrap(), tree);
    w.store.delete_issue(short).await.unwrap();
    let (status, told) = w.send("PATCH", &path, STRANGER, Some(archive)).await;
    assert_eq!(status, ok, "{told}");
    let said = work(guest).await.unwrap_err();
    assert!(said.contains("not there any more"), "{said}");
    let (status, _) = choose(guest, STRANGER, join()).await;
    assert_eq!(status, missing);
    for folder in [repository, home] {
        let _ = std::fs::remove_dir_all(&folder);
    }
}

/// Closing the working copy of a task: who may, when, and what becomes of
/// what is in it.
#[cfg(unix)]
// Two threads, so that one that waits for ever does not stop the clock too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worktree_is_closed_without_losing_work() {
    use paperclip_adapters::git_worktree::{WorktreePlan, make_worktree};
    use paperclip_db::StoreError;
    use paperclip_db::execution_workspace_close::{ClosedBy, ClosingNote, STILL_USED};
    use paperclip_db::project_workspaces::{WorkspaceChange, WorkspacePlace};
    use paperclip_db::task_worktrees::{
        MadeWorktree, NewWorktree, WorktreeCommands, WorktreeOwner,
    };
    use paperclip_db::workspace_operations::NewTaskWorkspaceJob;
    use paperclip_server::services::workspace_sweep::{Stayed, sweep};

    let w = World::new().await;
    let site = w.store.create_project(w.company, None, "Site", None).await;
    let site = site.unwrap().id;
    let place = WorkspacePlace {
        company_id: w.company,
        project_id: site,
        may_name_folder: true,
    };
    let repository = work_folder().canonicalize().unwrap();
    let git = |args: &[&str]| -> String {
        let mut git = std::process::Command::new("git");
        git.args(["-c", "user.name=T", "-c", "user.email=t@example.test"]);
        let done = git.args(args).current_dir(&repository).output().unwrap();
        let why = String::from_utf8_lossy(&done.stderr);
        assert!(done.status.success(), "{args:?} {why}");
        String::from_utf8_lossy(&done.stdout).trim().to_owned()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "one"]);
    let new = WorkspaceChange {
        cwd: Some(Some(repository.to_string_lossy().into_owned())),
        ..WorkspaceChange::default()
    };
    let made = w.store.create_project_workspace(place, &new).await.unwrap();
    let workspace: Uuid = made["id"].as_str().unwrap().parse().unwrap();
    let open = async |task: Uuid, branch: &str| {
        let plan = WorktreePlan {
            folder: repository.clone(),
            branch: branch.to_owned(),
            login: None,
            ..WorktreePlan::default()
        };
        let made = make_worktree(&plan).await.unwrap();
        let owner = WorktreeOwner {
            company_id: w.company,
            issue_id: task,
            project_id: site,
            project_workspace_id: workspace,
        };
        let new = NewWorktree {
            repository: repository.to_string_lossy().into_owned(),
            folder: made.folder.to_string_lossy().into_owned(),
            branch: branch.to_owned(),
            taken: false,
            base: None,
            repo_url: None,
            reopened: None,
            branch_there: false,
            not_agreed: None,
        };
        let (known, _) = w.store.claim_worktree(&owner, &new).await.unwrap();
        let details = MadeWorktree {
            branch: made.branch,
            base: made.base,
            base_hash: made.base_hash,
            branch_created: true,
            commands: WorktreeCommands::default(),
            prepared: true,
            not_agreed: None,
        };
        w.store.open_worktree(known.id, &details).await.unwrap();
        (
            format!("/api/execution-workspaces/{}", known.id),
            made.folder,
        )
    };
    let (ok, conflict) = (StatusCode::OK, StatusCode::CONFLICT);
    let task = w.task("Build it", Some(site)).await;

    // A folder nobody here knows of is no task's, and does not become one's.
    let owner = WorktreeOwner {
        company_id: w.company,
        issue_id: task,
        project_id: site,
        project_workspace_id: workspace,
    };
    let mut new = NewWorktree {
        repository: repository.to_string_lossy().into_owned(),
        folder: repository.join("found").to_string_lossy().into_owned(),
        branch: "found".to_owned(),
        taken: true,
        base: None,
        repo_url: None,
        reopened: None,
        branch_there: false,
        not_agreed: None,
    };
    for _ in 0..2 {
        let refused = w.store.claim_worktree(&owner, &new).await;
        assert!(
            matches!(refused, Err(StoreError::Conflict(_))),
            "{refused:?}"
        );
    }
    new.taken = false;
    let (known, fresh) = w.store.claim_worktree(&owner, &new).await.unwrap();
    assert!(fresh);
    // Its own is found there again.
    new.taken = true;
    let (again, fresh) = w.store.claim_worktree(&owner, &new).await.unwrap();
    assert!(!fresh && again.id == known.id);
    w.store.forget_worktree(known.id).await.unwrap();

    let (one, folder) = open(task, "one").await;
    let readiness = format!("{one}/close-readiness");
    let look = async || {
        let (status, told) = w.send("GET", &readiness, STRANGER, None).await;
        assert_eq!(status, ok, "{told}");
        told
    };
    let archive = || Some(json!({ "status": "archived" }));

    // Not while its task is open, or a run is in it.
    let told = look().await;
    assert_eq!(told["state"], "blocked", "{told}");
    let (status, _) = w.send("PATCH", &one, STRANGER, archive()).await;
    assert_eq!(status, conflict);
    w.run("UPDATE issues SET status = 'done' WHERE id = ?", task)
        .await;
    let run = w.run_on(task).await;
    w.run(
        "UPDATE heartbeat_runs SET status = 'running' WHERE id = ?",
        run,
    )
    .await;
    let (status, told) = w.send("PATCH", &one, STRANGER, archive()).await;
    assert_eq!(status, conflict, "{told}");
    w.run(
        "UPDATE heartbeat_runs SET status = 'succeeded' WHERE id = ?",
        run,
    )
    .await;

    // Only its name and its state are for people to change.
    for (key, body, expected) in [
        (VIEWER, archive(), StatusCode::FORBIDDEN),
        (AGENT, archive(), StatusCode::FORBIDDEN),
        (
            ADMIN,
            Some(json!({ "providerRef": "/" })),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            ADMIN,
            Some(json!({ "status": "cleanup_failed" })),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            STRANGER,
            Some(json!({ "name": "Mine", "status": "idle" })),
            ok,
        ),
    ] {
        let (status, told) = w.send("PATCH", &one, key, body).await;
        assert_eq!(status, expected, "{key} {told}");
    }

    std::fs::write(folder.join("new"), "work").unwrap();
    let told = look().await;
    assert_eq!(told["state"], "ready_with_warnings", "{told}");
    assert_eq!(told["git"]["untrackedEntryCount"], 1);
    let (status, told) = w.send("PATCH", &one, STRANGER, archive()).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(
        (&told["name"], &told["status"]),
        (&json!("Mine"), &json!("archived"))
    );
    assert!(told["cleanupReason"].as_str().unwrap().contains("rescue"));
    assert!(!folder.exists());
    let rescue = git(&[
        "branch",
        "--list",
        "--format=%(refname:short)",
        "paperclip/*",
    ]);
    assert_eq!(git(&["show", &format!("{rescue}:new")]), "work");
    // Its own branch held nothing that is not in the base.
    assert_eq!(git(&["branch", "--list", "one"]), "");
    // Once more is no other closing; opening it again comes later.
    let (status, _) = w.send("PATCH", &one, STRANGER, archive()).await;
    assert_eq!(status, ok);
    let again = Some(json!({ "status": "active" }));
    let (status, _) = w.send("PATCH", &one, STRANGER, again).await;
    assert_eq!(status, conflict);

    // It goes by itself a day after its task and all below it are over, when
    // nothing would be lost with it.
    let state = AppState::new(w.store.clone(), Config::from_getter(|_| None).unwrap());
    let mut stayed = Stayed::default();
    let mut all = Vec::new();
    let id_of = |path: &str| path.rsplit('/').next().unwrap().parse::<Uuid>().unwrap();
    let unused = "UPDATE execution_workspaces SET last_used_at = ? WHERE id = ?";
    for name in [
        "merged",
        "cancelled",
        "ahead",
        "dirty",
        "recent",
        "used",
        "elsewhere",
        "above",
        "busy",
        "open",
    ] {
        let task = w.task(name, Some(site)).await;
        let (path, folder) = open(task, name).await;
        let over = match name {
            "open" | "recent" => None,
            "cancelled" => {
                Some("UPDATE issues SET status = 'cancelled', cancelled_at = ?1 WHERE id = ?2")
            }
            _ => Some("UPDATE issues SET status = 'done', completed_at = ?1 WHERE id = ?2"),
        };
        if let Some(over) = over {
            w.exec(over, &[STAMP, &task.to_string()]).await;
        }
        if name != "used" {
            w.exec(unused, &[STAMP, &id_of(&path).to_string()]).await;
        }
        all.push((name, task, path, folder));
    }
    let of = |name: &str| all.iter().find(|one| one.0 == name).unwrap();
    let just = "UPDATE issues SET status = 'done', completed_at = updated_at WHERE id = ?";
    w.run(just, of("recent").1).await;
    let under = "UPDATE issues SET parent_id = ?1 WHERE id = ?2";
    let (above, below) = (of("above").1.to_string(), of("open").1.to_string());
    w.exec(under, &[&above, &below]).await;
    let run = w.run_on(of("busy").1).await;
    w.run(
        "UPDATE heartbeat_runs SET status = 'queued' WHERE id = ?",
        run,
    )
    .await;
    std::fs::write(of("dirty").3.join("new"), "work").unwrap();
    let ahead = of("ahead").3.to_string_lossy().into_owned();
    git(&["-C", &ahead, "commit", "-q", "--allow-empty", "-m", "mine"]);
    let elsewhere = of("elsewhere").3.to_string_lossy().into_owned();
    git(&["-C", &elsewhere, "checkout", "-q", "--detach"]);
    // What tears it down does not run without anybody asking.
    let never = repository.join("never");
    let teardown = format!("touch '{}'", never.display());
    let policy = json!({ "enabled": true, "workspaceStrategy": { "teardownCommand": teardown } });
    let set = w
        .store
        .set_project_execution_policy(w.company, site, &policy);
    set.await.unwrap();
    assert_eq!(sweep(&state, &mut stayed).await, 2);
    assert!(!never.exists());
    let none = json!({});
    let set = w.store.set_project_execution_policy(w.company, site, &none);
    set.await.unwrap();
    for (name, _, path, folder) in &all {
        let gone = ["merged", "cancelled"].contains(name);
        assert_eq!(folder.exists(), !gone, "{name}");
        let (_, told) = w.send("GET", path, STRANGER, None).await;
        let expected = if gone { "archived" } else { "active" };
        assert_eq!(told["status"], expected, "{name} {told}");
        assert_eq!(told["cleanupReason"] == "issue_terminal", gone, "{told}");
    }
    // Merged meanwhile, it goes when it is looked at again.
    git(&["merge", "-q", "--ff-only", "ahead"]);
    assert_eq!(sweep(&state, &mut stayed).await, 0);
    // Whether it is over is asked again when it begins.
    let day = ClosedBy::Finished(std::time::Duration::from_secs(24 * 60 * 60));
    let recent = w
        .store
        .begin_workspace_close(id_of(&of("recent").2), day)
        .await;
    let still = matches!(&recent, Err(StoreError::Conflict(why)) if why == STILL_USED);
    assert!(still, "{recent:?}");
    // One that is in use is not half closed, whatever somebody saw before.
    let ahead_id = id_of(&of("ahead").2);
    let other = ClosedBy::Unfinished;
    let refused = w.store.begin_workspace_close(ahead_id, other).await;
    let still = matches!(&refused, Err(StoreError::Conflict(why)) if why == STILL_USED);
    assert!(still, "{refused:?}");
    // The server stopped before anything went: it is in use again.
    let begun = w
        .store
        .begin_workspace_close(id_of(&of("ahead").2), day)
        .await;
    begun.unwrap();
    assert_eq!(sweep(&state, &mut Stayed::default()).await, 0);
    let (_, told) = w.send("GET", &of("ahead").2, STRANGER, None).await;
    assert_eq!(told["status"], "active", "{told}");
    assert!(of("ahead").3.exists());
    assert_eq!(sweep(&state, &mut Stayed::default()).await, 1);
    assert!(!of("ahead").3.exists());
    // It stopped after that: this goes to the end, also when its task went on.
    let half = w.task("Half", Some(site)).await;
    let (path, folder) = open(half, "half").await;
    let id = id_of(&path);
    let over = "UPDATE issues SET status = 'done', completed_at = ?1 WHERE id = ?2";
    w.exec(over, &[STAMP, &half.to_string()]).await;
    w.exec(unused, &[STAMP, &id.to_string()]).await;
    let (_, generation) = w.store.begin_workspace_close(id, day).await.unwrap();
    let head = git(&["rev-parse", "half"]);
    let note = ClosingNote {
        saved: Some(&head),
        removing: true,
        ..ClosingNote::default()
    };
    let noted = w.store.note_workspace_closing(id, generation, note);
    assert!(noted.await.unwrap());
    w.run("UPDATE issues SET status = 'todo' WHERE id = ?", half)
        .await;
    sweep(&state, &mut Stayed::default()).await;
    let (_, told) = w.send("GET", &path, STRANGER, None).await;
    assert_eq!(told["status"], "archived", "{told}");
    assert!(!folder.exists());
    let filed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM activity_log WHERE actor_type = 'system' \
         AND action = 'execution_workspace.issue_terminal_archived'",
    )
    .fetch_one(w.store.pool())
    .await
    .unwrap();
    assert_eq!(filed, 4);

    // What cannot be saved is not taken away.
    let next = w.task("Next", Some(site)).await;
    let (two, folder) = open(next, "two").await;
    w.run("UPDATE issues SET status = 'done' WHERE id = ?", next)
        .await;
    git(&["init", "-q", folder.join("inner").to_str().unwrap()]);
    let (status, told) = w.send("PATCH", &two, STRANGER, archive()).await;
    assert_eq!(status, conflict, "{told}");
    assert!(folder.join("inner").exists());
    let (_, told) = w.send("GET", &two, STRANGER, None).await;
    assert_eq!(told["status"], "active");

    // It fails after it was looked at: nothing is gone, and it is in use
    // again.
    let two_id: Uuid = two.rsplit('/').next().unwrap().parse().unwrap();
    let (_, first) = w
        .store
        .begin_workspace_close(two_id, ClosedBy::People)
        .await
        .unwrap();
    let end = async |generation: i64| {
        let ended = w
            .store
            .end_workspace_close(two_id, generation, false, Some("why"));
        assert!(ended.await.unwrap());
        w.send("GET", &two, STRANGER, None).await.1
    };
    let told = end(first).await;
    assert_eq!(
        (&told["status"], &told["closedAt"]),
        (&json!("active"), &Value::Null)
    );

    // The server stopped while it removed the files: that goes on, and says
    // again where the work is.
    std::fs::remove_dir_all(folder.join("inner")).unwrap();
    git(&["branch", "saved"]);
    let (_, second) = w
        .store
        .begin_workspace_close(two_id, ClosedBy::People)
        .await
        .unwrap();
    let noted = async |generation| {
        let note = ClosingNote {
            rescued: [Some("saved"), None],
            saved: Some("saved"),
            removing: true,
            ..ClosingNote::default()
        };
        let noted = w.store.note_workspace_closing(two_id, generation, note);
        noted.await.unwrap()
    };
    assert!(!noted(first).await && noted(second).await);
    std::fs::remove_file(folder.join(".git")).unwrap();
    std::fs::write(folder.join("rest"), "rest").unwrap();
    let told = end(second).await;
    assert_eq!(told["status"], "cleanup_failed");
    // Nobody gets that folder before it is closed, nor its own task.
    let foreign = w.task("Foreign", Some(site)).await;
    for task in [next, foreign] {
        let owner = WorktreeOwner {
            company_id: w.company,
            issue_id: task,
            project_id: site,
            project_workspace_id: workspace,
        };
        let new = NewWorktree {
            repository: repository.to_string_lossy().into_owned(),
            folder: folder.to_string_lossy().into_owned(),
            branch: "two".to_owned(),
            taken: false,
            base: None,
            repo_url: None,
            reopened: None,
            branch_there: false,
            not_agreed: None,
        };
        let refused = w.store.claim_worktree(&owner, &new).await;
        assert!(matches!(refused, Err(StoreError::Conflict(_))));
    }
    // Sent twice, it is closed once, and neither waits for ever.
    let both = async {
        tokio::join!(
            w.send("PATCH", &two, STRANGER, archive()),
            w.send("PATCH", &two, STRANGER, archive()),
        )
    };
    let limit = std::time::Duration::from_secs(120);
    let (first, second) = tokio::time::timeout(limit, both).await.unwrap();
    let ends = [first.0, second.0];
    assert!(ends.contains(&ok), "{} {}", first.1, second.1);
    assert!(ends.iter().all(|end| [ok, conflict].contains(end)));
    let (_, told) = w.send("GET", &two, STRANGER, None).await;
    assert_eq!(told["status"], "archived", "{told}");
    assert!(
        told["cleanupReason"]
            .as_str()
            .unwrap()
            .contains("\"saved\"")
    );
    assert!(!folder.exists());

    // What the project set up runs in it first: a cleanup command only when
    // somebody here said it. What it takes away was saved before.
    w.plain_member().await;
    let third = w.task("Third", Some(site)).await;
    let (three, folder) = open(third, "three").await;
    w.run("UPDATE issues SET status = 'done' WHERE id = ?", third)
        .await;
    std::fs::write(folder.join("new"), "work").unwrap();
    let ran = repository.join("ran");
    let cleanup = format!("echo cleanup >> '{}'; rm new", ran.display());
    let teardown = format!("pwd -P >> '{}'; exit 4", ran.display());
    let policy = json!({ "enabled": true, "workspaceStrategy": { "teardownCommand": teardown } });
    let store = &w.store;
    let set = store.set_project_execution_policy(w.company, site, &policy);
    set.await.unwrap();
    let set = "UPDATE project_workspaces SET cleanup_command = ? WHERE id = ?";
    w.exec(set, &[&cleanup, &workspace.to_string()]).await;
    let ready = format!("{three}/close-readiness");
    let count = |told: &Value| {
        let all = told["plannedActions"].as_array().unwrap().iter();
        all.filter(|one| one["kind"] == "teardown_command").count()
    };
    let (_, told) = w.send("GET", &ready, STRANGER, None).await;
    assert_eq!(count(&told), 1, "{told}");
    assert!(told["warnings"].to_string().contains("came with a package"));
    // Said again as it is, by somebody who may.
    let all = format!("/api/projects/{site}/workspaces");
    let path = format!("{all}/{workspace}");
    for (key, confirmed) in [(PLAIN, false), (STRANGER, true)] {
        let same = Some(json!({ "cleanupCommand": cleanup }));
        let (_, told) = w.send("PATCH", &path, key, same).await;
        let (_, known) = w.send("GET", &all, ADMIN, None).await;
        let known = &known[0]["cleanupCommandConfirmed"];
        assert_eq!(*known, confirmed, "{key} {told}");
    }
    // None on a branch that nobody agreed to who may name commands.
    let named = "UPDATE issues SET workspace_refs_unconfirmed = 1 WHERE id = ?";
    w.run(named, third).await;
    let (_, told) = w.send("GET", &ready, STRANGER, None).await;
    assert_eq!(count(&told), 0, "{told}");
    assert!(told["warnings"].to_string().contains("nobody who may name"));
    let agreed = "UPDATE issues SET workspace_refs_unconfirmed = 0 WHERE id = ?";
    w.run(agreed, third).await;
    let (_, told) = w.send("GET", &ready, STRANGER, None).await;
    assert_eq!(count(&told), 2, "{told}");
    // Not while a command runs there. One that a stopped server left does not.
    let job = NewTaskWorkspaceJob {
        company_id: w.company,
        workspace_id: three.rsplit('/').next().unwrap().parse().unwrap(),
        run_id: None,
        issue_id: Some(third),
        phase: "workspace_provision",
        command: "make".to_owned(),
        cwd: folder.to_string_lossy().into_owned(),
        metadata: json!({}),
        closing: false,
        control: None,
    };
    let claim = w.store.start_task_workspace_job(&job).await.unwrap();
    let claim = claim.unwrap();
    let left = claim.id();
    let (status, told) = w.send("PATCH", &three, STRANGER, archive()).await;
    assert_eq!(status, conflict, "{told}");
    let old = "UPDATE workspace_operations SET updated_at = ? WHERE id = ?";
    w.exec(old, &[STAMP, &left.to_string()]).await;
    let state = async || -> String {
        let sql = "SELECT status FROM workspace_operations WHERE id = ?";
        let state = sqlx::query_scalar(sql).bind(left.to_string());
        state.fetch_one(w.store.pool()).await.unwrap()
    };
    w.store.settle_abandoned_operations().await.unwrap();
    assert_eq!(state().await, "running");
    drop(claim);
    w.store.settle_abandoned_operations().await.unwrap();
    assert_eq!(state().await, "failed");
    let (status, told) = w.send("PATCH", &three, STRANGER, archive()).await;
    assert_eq!(status, ok, "{told}");
    let reason = told["cleanupReason"].as_str().unwrap();
    assert!(reason.contains("exit code 4"), "{reason}");
    let expected = format!("cleanup\n{}\n", folder.display());
    assert_eq!(std::fs::read_to_string(&ran).unwrap(), expected);
    let (_, rest) = reason.split_once("on the branch \"").unwrap();
    let (branch, _) = rest.split_once('"').unwrap();
    assert_eq!(git(&["show", &format!("{branch}:new")]), "work");
    assert!(!folder.exists());

    // Who may not read the task learns nothing of it here.
    let feed = format!("/api/companies/{}/activity", w.company);
    let (_, told) = w.send("GET", &feed, STRANGER, None).await;
    let one_id = one.rsplit('/').next().unwrap();
    let is_told = |told: &Value| {
        let mut all = told.as_array().unwrap().iter();
        all.any(|entry| entry["entityId"] == one_id)
    };
    assert!(is_told(&told), "{told}");
    w.run(
        "UPDATE issues SET visibility = 'private', privacy_root_issue_id = id WHERE id = ?",
        task,
    )
    .await;
    let (_, told) = w.send("GET", &feed, STRANGER, None).await;
    assert!(!is_told(&told), "{told}");
    for (method, path, body) in [("GET", &readiness, None), ("PATCH", &one, archive())] {
        let (status, _) = w.send(method, path, STRANGER, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    let _ = std::fs::remove_dir_all(&repository);
}

/// After a start of the host the services come back that should run, and no
/// others.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn services_that_should_run_are_started_with_the_server() {
    use paperclip_db::project_workspaces::{WorkspaceChange, WorkspacePlace};
    use paperclip_server::services::workspace_services::{find_again, start_wanted, stop};

    let told = tracing_subscriber::fmt().with_test_writer().finish();
    let _told = tracing::subscriber::set_default(told);
    let w = World::new().await;
    let folder = work_folder();
    let home = folder.join("home");
    let config = Config::from_getter(|key| {
        (key == "PAPERCLIP_HOME").then(|| home.to_string_lossy().into_owned())
    });
    let state = AppState::new(w.store.clone(), config.unwrap());
    let site = w.store.create_project(w.company, None, "Site", None).await;
    let place = WorkspacePlace {
        company_id: w.company,
        project_id: site.unwrap().id,
        may_name_folder: true,
    };
    let add = async |desired: &str, states: Value| -> Uuid {
        let config = json!({
            "workspaceRuntime": { "services": [
                { "name": "bad", "command": "exit 3" },
                { "name": "good", "command": "exec sleep 120" },
                { "name": "off", "command": "exec sleep 120" },
                { "name": "by-hand", "command": "exec sleep 120" },
            ] },
            "desiredState": desired,
            "serviceStates": states,
        });
        let new = WorkspaceChange {
            cwd: Some(Some(folder.to_string_lossy().into_owned())),
            runtime_config: Some(config.as_object().cloned()),
            ..WorkspaceChange::default()
        };
        let made = w.store.create_project_workspace(place, &new).await.unwrap();
        made["id"].as_str().unwrap().parse().unwrap()
    };
    let one = add(
        "running",
        json!({ "0": "running", "1": "running", "2": "stopped", "3": "manual" }),
    );
    let one = one.await;
    let stopped = add("stopped", json!({ "1": "running" })).await;
    let live = async |id: Uuid| {
        let known = w.store.workspace_services(w.company, id).await.unwrap();
        let live = known.into_iter().filter(|service| service.live);
        live.collect::<Vec<_>>()
    };

    start_wanted(state.clone()).await;
    let first = live(one).await;
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0].name, "good");
    assert!(live(stopped).await.is_empty());
    let (status, code, why): (String, Option<i64>, String) =
        sqlx::query_as("SELECT status, exit_code, stderr_excerpt FROM workspace_operations")
            .fetch_one(w.store.pool())
            .await
            .unwrap();
    assert_eq!((status.as_str(), code), ("failed", None));
    assert!(why.contains("exit code 3"), "{why}");

    // One that still runs is kept.
    find_again(&w.store).await.unwrap();
    start_wanted(state.clone()).await;
    let again = live(one).await;
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].identity, first[0].identity);
    stop(&w.store, &again[0]).await.unwrap();

    // Nothing starts for a project that was deleted, nor when the server is
    // about to stop.
    let stopping = AppState::new(w.store.clone(), state.config.clone());
    stopping.shutdown.cancel();
    start_wanted(stopping).await;
    assert!(live(one).await.is_empty());
    w.store.delete_project(place.project_id).await.unwrap();
    start_wanted(state).await;
    assert!(live(one).await.is_empty());
    let _ = std::fs::remove_dir_all(&folder);
}

/// What a project and a task say about where work happens: who may say it,
/// what is taken over, and what is refused.
#[tokio::test]
async fn people_choose_where_a_task_is_worked_on() {
    use paperclip_db::project_workspaces::{WorkspaceChange, WorkspacePlace};

    let w = World::new().await;
    w.plain_member().await;
    let (ok, invalid) = (StatusCode::OK, StatusCode::UNPROCESSABLE_ENTITY);
    let forbidden = StatusCode::FORBIDDEN;
    let add = async |name: &str| {
        let made = w.store.create_project(w.company, None, name, None).await;
        let place = WorkspacePlace {
            company_id: w.company,
            project_id: made.unwrap().id,
            may_name_folder: true,
        };
        let new = WorkspaceChange {
            repo_url: Some(Some("https://host.test/a".to_owned())),
            ..WorkspaceChange::default()
        };
        let folder = w.store.create_project_workspace(place, &new).await.unwrap();
        (place.project_id, folder["id"].clone())
    };
    let (site, folder) = add("Site").await;
    let (_, elsewhere) = add("Other").await;

    // The policy of a project.
    let project = format!("/api/projects/{site}");
    let policy = |strategy: Value| {
        json!({ "executionWorkspacePolicy": {
            "enabled": true, "defaultMode": "isolated_workspace", "workspaceStrategy": strategy,
        } })
    };
    let plain = json!({ "type": "git_worktree", "baseRef": "main" });
    let command = json!({ "type": "git_worktree", "provisionCommand": "TOKEN=hidden-word make" });
    let parent = json!({ "type": "git_worktree", "worktreeParentDir": "/srv/trees" });
    for (key, strategy, expected) in [
        (PLAIN, plain.clone(), ok),
        (PLAIN, command.clone(), forbidden),
        (STRANGER, parent.clone(), forbidden),
        (ADMIN, parent, ok),
        (STRANGER, json!({ "type": "svn" }), invalid),
        (STRANGER, json!({ "baseRef": "-x" }), invalid),
        (STRANGER, command, ok),
    ] {
        let (status, told) = w.send("PATCH", &project, key, Some(policy(strategy))).await;
        assert_eq!(status, expected, "{key} {told}");
    }
    // It is read without its secret, and goes back as it was read.
    let (_, read) = w.send("GET", &project, STRANGER, None).await;
    assert!(!read.to_string().contains("hidden-word"), "{read}");
    let back = json!({ "executionWorkspacePolicy": read["executionWorkspacePolicy"] });
    let (status, told) = w.send("PATCH", &project, PLAIN, Some(back)).await;
    assert_eq!(status, ok, "{told}");
    let saved = w.store.get_project_execution_policy(site).await.unwrap();
    assert!(saved.unwrap().to_string().contains("hidden-word"));

    // The choice of a task.
    let issues = format!("/api/companies/{}/issues", w.company);
    let new = json!({
        "title": "Build it", "projectId": site, "projectWorkspaceId": folder,
        "executionWorkspacePreference": "isolated_workspace",
        "executionWorkspaceSettings": { "mode": "isolated_workspace", "workspaceStrategy": plain },
    });
    let (status, task) = w.send("POST", &issues, STRANGER, Some(new.clone())).await;
    assert_eq!(status, StatusCode::CREATED, "{task}");
    for key in [
        "projectWorkspaceId",
        "executionWorkspacePreference",
        "executionWorkspaceSettings",
    ] {
        assert_eq!(task[key], new[key], "{task}");
    }
    let one = format!("/api/issues/{}", task["id"].as_str().unwrap());
    let (_, read) = w.send("GET", &one, STRANGER, None).await;
    assert_eq!(read["projectWorkspaceId"], folder);

    // One below it takes over how, and says itself what differs.
    let below = async |mut body: Value| {
        body["allowDuplicate"] = json!(true);
        let path = format!("{one}/children");
        let (status, told) = w.send("POST", &path, STRANGER, Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{told}");
        told
    };
    let child = below(json!({ "title": "Part", "projectId": site })).await;
    assert_eq!(child["projectWorkspaceId"], folder, "{child}");
    assert_eq!(child["executionWorkspacePreference"], Value::Null);
    assert_eq!(
        child["executionWorkspaceSettings"],
        new["executionWorkspaceSettings"]
    );
    let shared = json!({ "mode": "shared_workspace" });
    let child = below(json!({
        "title": "Part", "projectId": site, "executionWorkspaceSettings": shared,
    }));
    assert_eq!(child.await["executionWorkspaceSettings"], shared);
    // It is in the same project unless it says another.
    let child = below(json!({ "title": "Part" })).await;
    assert_eq!(child["projectId"], json!(site), "{child}");
    assert_eq!(child["projectWorkspaceId"], folder, "{child}");

    let strategy = |strategy: Value| json!({ "executionWorkspaceSettings": { "workspaceStrategy": strategy } });
    for (key, body, expected) in [
        (
            STRANGER,
            json!({ "projectWorkspaceId": elsewhere }),
            invalid,
        ),
        (STRANGER, json!({ "projectWorkspaceId": "x" }), invalid),
        (
            STRANGER,
            json!({ "executionWorkspacePreference": "reuse_existing" }),
            invalid,
        ),
        (
            STRANGER,
            json!({ "executionWorkspaceSettings": { "networkEgress": {} } }),
            invalid,
        ),
        (
            PLAIN,
            strategy(json!({ "teardownCommand": "x" })),
            forbidden,
        ),
        (
            STRANGER,
            strategy(json!({ "worktreeParentDir": "/x" })),
            forbidden,
        ),
        (
            STRANGER,
            json!({ "projectWorkspaceId": null, "executionWorkspaceSettings": null }),
            ok,
        ),
    ] {
        let (status, told) = w.send("PATCH", &one, key, Some(body.clone())).await;
        assert_eq!(status, expected, "{body} {told}");
    }
    let (_, read) = w.send("GET", &one, STRANGER, None).await;
    assert_eq!(read["projectWorkspaceId"], Value::Null);
    assert_eq!(read["executionWorkspaceSettings"], Value::Null);
    assert_eq!(read["executionWorkspacePreference"], "isolated_workspace");
    let told: String = sqlx::query_scalar(
        "SELECT details FROM activity_log WHERE action = 'issue.updated' \
         ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .fetch_one(w.store.pool())
    .await
    .unwrap();
    let told: Value = serde_json::from_str(&told).unwrap();
    let changed = json!(["projectWorkspaceId", "executionWorkspaceSettings"]);
    assert_eq!(told["changedWorkspace"], changed);

    // Saying nothing is a choice too, and what is not here yet is said.
    let with_command = json!({ "executionWorkspaceSettings": {
        "mode": "isolated_workspace", "workspaceStrategy": { "provisionCommand": "make" },
    } });
    let set = async |key: &str, body: Value| w.send("PATCH", &one, key, Some(body)).await.0;
    assert_eq!(
        set(STRANGER, json!({ "projectWorkspaceId": folder })).await,
        ok
    );
    assert_eq!(set(STRANGER, with_command).await, ok);
    let child = below(json!({
        "title": "Part", "projectId": site, "executionWorkspaceSettings": null,
    }));
    assert_eq!(child.await["executionWorkspaceSettings"], Value::Null);
    for name in [
        "executionWorkspaceId",
        "workspaceSelection",
        "inheritExecutionWorkspaceFromIssueId",
    ] {
        assert_eq!(set(STRANGER, json!({ name: site })).await, invalid);
        assert_eq!(set(STRANGER, json!({ name: null })).await, ok);
    }

    // A command that is there runs on what is named, and goes only by the
    // right it came with.
    let children = format!("{one}/children");
    let settings = json!({ "workspaceStrategy": { "baseRef": "mine" } });
    let steered = json!({
        "title": "Part", "projectId": site, "executionWorkspaceSettings": settings,
    });
    let (status, _) = w.send("POST", &children, PLAIN, Some(steered)).await;
    assert_eq!(status, forbidden);
    let elsewhere = json!({ "projectWorkspaceId": null });
    assert_eq!(set(PLAIN, elsewhere).await, forbidden);
    // Another way to work drops the command, and the same place is no other.
    let without = json!({
        "title": "Other part", "projectId": site, "projectWorkspaceId": folder,
        "executionWorkspaceSettings": { "mode": "shared_workspace" },
    });
    let (status, told) = w.send("POST", &children, PLAIN, Some(without)).await;
    assert_eq!(status, StatusCode::CREATED, "{told}");
    let bare = below(json!({
        "title": "Part", "projectId": site, "executionWorkspaceSettings": null,
    }));
    let bare = format!("/api/issues/{}", bare.await["id"].as_str().unwrap());
    let elsewhere = Some(json!({ "projectWorkspaceId": null }));
    let (status, _) = w.send("PATCH", &bare, PLAIN, elsewhere).await;
    assert_eq!(status, forbidden);
    let none = json!({ "executionWorkspacePolicy": null });
    let (status, _) = w.send("PATCH", &project, PLAIN, Some(none.clone())).await;
    assert_eq!(status, forbidden);

    // What was changed meanwhile is not written over.
    let id: Uuid = task["id"].as_str().unwrap().parse().unwrap();
    let known = w.store.task_workspace(id).await.unwrap();
    assert_eq!(set(STRANGER, strategy(json!({}))).await, ok);
    let late = paperclip_db::task_workspace::TaskWorkspaceChange {
        settings: Some(known.settings.clone()),
        ..Default::default()
    };
    let store = &w.store;
    let late = store.change_task_workspace(w.company, id, &known, &late);
    assert!(late.await.is_err());
    let empty = json!({});
    let late = store.replace_project_policy(w.company, site, &Value::Null, &empty, None);
    assert!(late.await.is_err());
    let (status, _) = w.send("PATCH", &project, STRANGER, Some(none)).await;
    assert_eq!(status, ok);

    // A project can be made with its policy.
    let projects = format!("/api/companies/{}/projects", w.company);
    let mut new = policy(plain.clone());
    new["name"] = json!("Third");
    let (status, made) = w.send("POST", &projects, STRANGER, Some(new.clone())).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(
        made["executionWorkspacePolicy"],
        new["executionWorkspacePolicy"]
    );
    let (status, _) = w.send("POST", &projects, AGENT, Some(new.clone())).await;
    assert_eq!(status, forbidden);
    // Also when it is asked for again.
    new["idempotencyKey"] = json!("third");
    let (_, made) = w.send("POST", &projects, STRANGER, Some(new.clone())).await;
    let (status, again) = w.send("POST", &projects, STRANGER, Some(new.clone())).await;
    assert_eq!((status, &again["id"]), (ok, &made["id"]));
    assert_eq!(
        again["executionWorkspacePolicy"],
        new["executionWorkspacePolicy"]
    );

    // An agent says it for its own task, while its work is trusted, and
    // names no command.
    let assigned = "UPDATE issues SET assignee_agent_id = ? WHERE id = ?";
    w.exec(assigned, &[&w.agent.to_string(), &id.to_string()])
        .await;
    let shared = json!({ "executionWorkspaceSettings": { "mode": "shared_workspace" } });
    assert_eq!(set(AGENT, shared.clone()).await, ok);
    let command = strategy(json!({ "teardownCommand": "x" }));
    assert_eq!(set(AGENT, command).await, forbidden);
    let low = json!({ "authorizationPolicy": { "trustPreset": "low_trust_review" } });
    w.exec(
        "UPDATE agents SET permissions = ? WHERE id = ?",
        &[&low.to_string(), &w.agent.to_string()],
    )
    .await;
    assert_eq!(set(AGENT, shared.clone()).await, forbidden);

    // Who sees a task and not its project is not told of the project, nor
    // chooses there.
    let vault = w.private_project().await;
    let open = w.task("Open", Some(vault)).await;
    let set = "UPDATE issues SET execution_workspace_settings = ? WHERE id = ?";
    let hidden = json!({ "workspaceStrategy": { "baseRef": "hidden-word" } });
    w.exec(set, &[&hidden.to_string(), &open.to_string()]).await;
    let grant = "INSERT INTO issue_access_grants (id, issue_id, subject_type, subject_id, \
         source, created_at) SELECT 'grant', ?, 'user', id, 'explicit', created_at \
         FROM \"user\" WHERE name = ?";
    w.exec(grant, &[&open.to_string(), STRANGER]).await;
    let path = format!("/api/issues/{open}");
    let (status, read) = w.send("GET", &path, STRANGER, None).await;
    assert_eq!(status, ok);
    assert!(read["projectId"].is_null(), "{read}");
    assert!(!read.to_string().contains("hidden-word"), "{read}");
    let (status, _) = w.send("PATCH", &path, STRANGER, Some(shared)).await;
    assert_eq!(status, forbidden);
}

/// Further repositories for a task: who asks for which, and what a run does
/// with them. None is fetched here, as that needs the network.
#[cfg(unix)]
#[tokio::test]
async fn a_task_gets_further_repositories() {
    use paperclip_db::workspace_repositories::RepositoryPlace;
    use paperclip_domain::HeartbeatRunStatus;
    use paperclip_server::services::heartbeat;
    use tokio_util::sync::CancellationToken;

    let w = World::new().await;
    w.plain_member().await;
    let home = work_folder().canonicalize().unwrap();
    // The server that is asked is the one that runs them.
    let config = Config::from_getter(|key| {
        (key == "PAPERCLIP_HOME").then(|| home.to_string_lossy().into_owned())
    });
    let w = World {
        router: app(AppState::new(w.store.clone(), config.unwrap())),
        ..w
    };
    let marker = home.join("found");
    let config = json!({
        "command": "sh", "args": ["-c", "pwd -P > \"$0\"", marker.to_string_lossy()],
    });
    let agent = w.agent.to_string();
    let set = "UPDATE agents SET adapter_config = ? WHERE id = ?";
    w.exec(set, &[&config.to_string(), &agent]).await;
    let task = w.task("Compare them", None).await;
    let assigned = "UPDATE issues SET assignee_agent_id = ? WHERE id = ?";
    w.exec(assigned, &[&agent, &task.to_string()]).await;
    let registry = paperclip_adapters::Registry::new();
    let work = async || -> Result<std::path::PathBuf, String> {
        w.lets_time_pass().await;
        let _ = std::fs::remove_file(&marker);
        let payload = json!({ "issueId": task });
        let woken = w.store.enqueue_wakeup(
            w.company,
            w.agent,
            Some(task),
            "on_demand",
            None,
            &payload,
            None,
            None,
            None,
        );
        woken.await.unwrap();
        let never = CancellationToken::new();
        let host = RunHost::at(&home);
        let done = heartbeat::run_once_with_shutdown(
            &w.store,
            &registry,
            w.agent,
            None,
            None,
            Some(&host),
            &never,
        );
        let run = done.await.unwrap().unwrap().run;
        if run.status == HeartbeatRunStatus::Failed {
            assert!(!marker.exists());
            return Err(run.error.unwrap_or_default());
        }
        let found = std::fs::read_to_string(&marker).unwrap();
        Ok(found.trim_end().into())
    };
    let path = format!("/api/issues/{task}/workspace/repositories");
    let of = |address: &str| json!({ "kind": "url", "url": address });
    let body = |source: Value, git_ref: Option<&str>, key: &str| json!({ "repository": source, "ref": git_ref, "requestKey": key });
    let look = async || {
        let path = format!("/api/issues/{task}/workspace");
        let (status, told) = w.send("GET", &path, PLAIN, None).await;
        assert_eq!(status, StatusCode::OK, "{told}");
        told
    };
    let (ok, forbidden, missing) = (StatusCode::OK, StatusCode::FORBIDDEN, StatusCode::NOT_FOUND);
    let (conflict, wrong) = (StatusCode::CONFLICT, StatusCode::UNPROCESSABLE_ENTITY);
    let site = "https://github.com/Acme/site";

    let told = look().await;
    assert_eq!(told["repositories"], json!([]), "{told}");
    let prepare = &told["capabilities"]["prepareRepository"];
    assert_eq!(prepare, "next_normal_admission", "{told}");
    let catalog = json!({ "kind": "catalog", "id": "1" });
    for (key, sent, expected) in [
        (VIEWER, body(of(site), None, "a"), forbidden),
        // Without a run of this task.
        (AGENT, body(of(site), None, "a"), forbidden),
        (PLAIN, body(catalog, None, "a"), forbidden),
        (PLAIN, body(of("https://127.0.0.1/a/b"), None, "a"), wrong),
        (PLAIN, body(of("file:///etc"), None, "a"), wrong),
        (PLAIN, body(of(site), Some("--upload-pack=x"), "a"), wrong),
        (PLAIN, body(of(site), None, ""), wrong),
        (PLAIN, body(json!({ "kind": "url" }), None, "a"), wrong),
    ] {
        let (status, told) = w.send("POST", &path, key, Some(sent.clone())).await;
        assert_eq!(status, expected, "{key} {sent} {told}");
    }
    // The same again is no other request.
    let mut id = String::new();
    for (address, key) in [
        (site, "first"),
        (site, "first"),
        ("https://github.com/acme/site.git", "second"),
    ] {
        let sent = body(of(address), None, key);
        let (status, told) = w.send("POST", &path, PLAIN, Some(sent)).await;
        assert_eq!(status, ok, "{told}");
        assert_eq!(told["kind"], "requires_next_admission", "{told}");
        let now = told["operationId"].as_str().unwrap();
        assert!(id.is_empty() || id == now, "{told}");
        now.clone_into(&mut id);
    }
    let other = "https://github.com/acme/other";
    for sent in [
        body(of(site), Some("side"), "third"),
        body(of(other), None, "first"),
    ] {
        let (status, told) = w.send("POST", &path, PLAIN, Some(sent)).await;
        assert_eq!(status, conflict, "{told}");
    }
    let repositories = look().await["repositories"].clone();
    assert_eq!(repositories.as_array().unwrap().len(), 1);
    assert_eq!(repositories[0]["state"], "pending", "{repositories}");
    let relative = repositories[0]["relativePath"].as_str().unwrap();

    // Not over what is there.
    let own = home.join("run-folders/tasks").join(task.to_string());
    let place = own.join(relative);
    std::fs::create_dir_all(&place).unwrap();
    std::fs::write(place.join("mine"), "mine").unwrap();
    let said = work().await.unwrap_err();
    assert!(said.contains("Move that away"), "{said}");
    assert!(!said.contains(home.to_str().unwrap()), "{said}");
    assert!(place.join("mine").exists());
    let now = &look().await["repositories"][0];
    assert_eq!(now["state"], "needs_repair", "{now}");
    assert_eq!(now["failureCode"], "repository_preparation_failed", "{now}");
    // Not on another ref while something is there.
    let sent = body(of(site), Some("side"), "third");
    let (status, _) = w.send("POST", &path, PLAIN, Some(sent)).await;
    assert_eq!(status, conflict);

    // Such a request can be taken back, and what is there stays.
    let (status, told) = w.send("DELETE", &format!("{path}/{id}"), PLAIN, None).await;
    assert_eq!(status, ok, "{told}");
    assert!(place.join("mine").exists());
    assert_eq!(work().await.unwrap(), own);
    let sent = body(of(site), None, "first");
    let (status, told) = w.send("POST", &path, PLAIN, Some(sent)).await;
    assert_eq!(status, ok, "{told}");
    let id = told["operationId"].as_str().unwrap().to_owned();

    // One that was fetched for this request, and was not noted.
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let note = json!({ "version": 1, "repositoryId": id, "pinnedCommit": commit,
        "branch": "main" });
    let git = place.join(".git");
    std::fs::create_dir(&git).unwrap();
    std::fs::write(git.join("paperclip-workspace-owner.json"), note.to_string()).unwrap();
    assert_eq!(work().await.unwrap(), own);
    let now = &look().await["repositories"][0];
    assert_eq!(now["state"], "ready", "{now}");
    assert_eq!(now["pinnedCommit"], commit, "{now}");
    assert_eq!(now["branchName"], "main", "{now}");
    assert!(place.join("mine").exists());

    // A ref that is not there can be put right, or the request taken back.
    let sent = body(of(other), Some("gone"), "other");
    let (status, told) = w.send("POST", &path, PLAIN, Some(sent)).await;
    assert_eq!(status, ok, "{told}");
    let second = told["operationId"].as_str().unwrap().to_owned();
    let failed = "UPDATE execution_workspace_repositories SET state = 'needs_repair', \
         failure_code = 'repository_ref_not_found' WHERE id = ?";
    w.exec(failed, &[&second]).await;
    let sent = body(of(other), Some("main"), "again");
    let (status, told) = w.send("POST", &path, PLAIN, Some(sent)).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(told["operationId"], *second, "{told}");
    assert_eq!(told["repository"]["requestedRef"], "main", "{told}");
    assert_eq!(told["repository"]["state"], "pending", "{told}");

    // Not for work that is not trusted, but what is there stays.
    let low = json!({ "authorizationPolicy": { "trustPreset": "low_trust_review",
        "trustBoundary": { "mode": "low_trust_review", "companyId": w.company, "rootIssueId": task } } });
    let trust = "UPDATE agents SET permissions = ? WHERE id = ?";
    w.exec(trust, &[&low.to_string(), &agent]).await;
    let sent = body(of("https://github.com/acme/third"), None, "last");
    let (status, told) = w.send("POST", &path, PLAIN, Some(sent.clone())).await;
    assert_eq!(status, forbidden, "{told}");
    let said = work().await.unwrap_err();
    assert!(said.contains("whose work is trusted"), "{said}");
    let back = format!("{path}/{second}");
    let (status, _) = w.send("DELETE", &back, VIEWER, None).await;
    assert_eq!(status, forbidden);
    for expected in [ok, missing] {
        let (status, told) = w.send("DELETE", &back, PLAIN, None).await;
        assert_eq!(status, expected, "{told}");
    }
    let (status, told) = w.send("DELETE", &format!("{path}/{id}"), PLAIN, None).await;
    assert_eq!(status, conflict, "{told}");
    assert_eq!(work().await.unwrap(), own);
    w.exec(trust, &["{}", &agent]).await;

    // An agent asks for the task its run works on, unless that is only
    // planned.
    let run = w.run_on(task).await;
    let (router, token) = w.run_token(run).await;
    let by_run = async |sent: &Value| {
        let request = Request::builder()
            .method("POST")
            .uri(&path)
            .header("host", "localhost")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(sent.to_string()))
            .unwrap();
        router.clone().oneshot(request).await.unwrap().status()
    };
    let mode = "UPDATE issues SET work_mode = ? WHERE id = ?";
    w.exec(mode, &["planning", &task.to_string()]).await;
    assert_eq!(by_run(&sent).await, forbidden);
    w.exec(mode, &["standard", &task.to_string()]).await;
    assert_eq!(by_run(&sent).await, ok);

    // One that was fetched before and is gone can get another ref, as the
    // first can be gone too.
    std::fs::remove_dir_all(&place).unwrap();
    let again = body(of(site), Some("side"), "third");
    let (status, told) = w.send("POST", &path, PLAIN, Some(again)).await;
    assert_eq!(status, ok, "{told}");
    assert_eq!(told["operationId"], *id, "{told}");
    assert_eq!(told["repository"]["pinnedCommit"], Value::Null, "{told}");
    assert_eq!(told["repository"]["state"], "pending", "{told}");
    // Or be taken back, but not while a run fetches it.
    let begun = "UPDATE execution_workspace_repositories SET state = 'preparing' WHERE id = ?";
    w.exec(begun, &[&id]).await;
    let back = format!("{path}/{id}");
    let (status, told) = w.send("DELETE", &back, PLAIN, None).await;
    assert_eq!(status, conflict, "{told}");
    let over = "UPDATE heartbeat_runs SET status = 'succeeded' WHERE id = ?";
    w.run(over, run).await;
    let (status, told) = w.send("DELETE", &back, PLAIN, None).await;
    assert_eq!(status, ok, "{told}");

    // A task below it begins with the same requests, one time, and not when
    // the one above is hidden from who reads it.
    let private = "UPDATE issues SET visibility = 'private' WHERE id = ?";
    let open = "UPDATE issues SET visibility = 'open' WHERE id = ?";
    let part = w.task("Part", None).await;
    let above = "UPDATE issues SET parent_id = ? WHERE id = ?";
    w.exec(above, &[&task.to_string(), &part.to_string()]).await;
    let first = Uuid::now_v7();
    for (set, expected) in [(private, 0), (open, 1), (open, 0)] {
        w.run(set, task).await;
        let taken = w.store.inherit_repositories(w.company, part, first).await;
        assert_eq!(taken.unwrap().taken.len(), expected);
    }
    let taken = w
        .store
        .repositories_in(w.company, RepositoryPlace::Task(part))
        .await
        .unwrap();
    assert!(taken.iter().all(|one| one.pinned_commit.is_none()));
    // What a person chose for the one above is for that alone.
    let mark = "UPDATE execution_workspace_repositories SET chosen_by_user_id = 'x' \
                WHERE task_id = ?";
    w.exec(mark, &[&task.to_string()]).await;
    let next = w.task("Next", None).await;
    w.exec(above, &[&task.to_string(), &next.to_string()]).await;
    let taken = w.store.inherit_repositories(w.company, next, first).await;
    let taken = taken.unwrap();
    assert_eq!((taken.taken.len(), taken.left.len()), (0, 1));
}
