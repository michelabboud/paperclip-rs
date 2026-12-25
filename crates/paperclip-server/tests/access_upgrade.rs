use std::net::SocketAddr;
use std::path::Path;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use paperclip_db::Store;
use paperclip_domain::{AgentStatus, ApprovalType};
use paperclip_server::auth::sha256_hex;
use paperclip_server::config::Config;
use paperclip_server::{AppState, app};
use serde_json::{Value, json};
use sqlx::Executor as _;
use tower::ServiceExt as _;
use uuid::Uuid;

const STAMP: &str = "2026-01-01T00:00:00Z";

async fn store_at_0057() -> Store {
    sqlx::any::install_default_drivers();
    let pool = sqlx::any::AnyPoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    pool.execute("PRAGMA foreign_keys=ON").await.unwrap();
    pool.execute(
        "CREATE TABLE schema_migrations (version TEXT PRIMARY KEY, applied_at TEXT NOT NULL)",
    )
    .await
    .unwrap();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../paperclip-db/migrations");
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            name.ends_with(".sql") && name < "0058"
        })
        .collect();
    files.sort();
    assert_eq!(files.len(), 57);
    for path in files {
        let sql = std::fs::read_to_string(&path).unwrap();
        pool.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(sql.as_str())))
            .await
            .unwrap();
        sqlx::query("INSERT INTO schema_migrations (version, applied_at) VALUES (?, ?)")
            .bind(path.file_stem().unwrap().to_str().unwrap())
            .bind(STAMP)
            .execute(&pool)
            .await
            .unwrap();
    }
    Store::from_pool(pool, true)
}

fn router(store: &Store) -> Router {
    app(AppState::new(
        store.clone(),
        Config::from_getter(|_| None).unwrap(),
    ))
}

async fn call(
    router: &Router,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost");
    if let Some(token) = bearer {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let body = match body {
        Some(body) => {
            request = request.header("content-type", "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let mut request = request.body(body).unwrap();
    request.extensions_mut().insert(ConnectInfo(
        "127.0.0.1:49152".parse::<SocketAddr>().unwrap(),
    ));
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

/// Written as it was then: the store of today knows columns that came later.
async fn agent(store: &Store, company_id: Uuid, name: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO agents (id, company_id, name, role, status, adapter_type, adapter_config, \
         created_at, updated_at) VALUES (?, ?, ?, 'engineer', 'idle', 'process', '{}', ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(name)
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn migration_0058_keeps_legacy_administrator_keys_working() {
    let store = store_at_0057().await;
    let admin = store
        .create_user("Admin", "admin@example.test", None)
        .await
        .unwrap()
        .id;
    store.set_user_instance_admin(admin, true).await.unwrap();
    let member = store
        .create_user("Member", "member@example.test", None)
        .await
        .unwrap()
        .id;
    let agent_company = store.create_company("Agent keys", "AK").await.unwrap().id;
    let board_company = store.create_company("Board keys", "BK").await.unwrap().id;
    let archived_company = store.create_company("Archived", "ARCH").await.unwrap().id;
    let revoked_company = store.create_company("Revoked", "REVK").await.unwrap().id;
    let admin_principal = admin.to_string();
    let legacy_braced_principal = format!(" {{{}}} ", admin_principal.to_uppercase());
    let legacy_simple_principal = admin.simple().to_string();
    let member_principal = member.to_string();

    let active_agent = agent(&store, agent_company, "Active").await;
    let archived_agent = agent(&store, archived_company, "Archived").await;
    let revoked_agent = agent(&store, revoked_company, "Revoked").await;
    let non_admin_agent = agent(&store, agent_company, "Non admin").await;
    for (agent_id, company_id, token, responsible) in [
        (
            active_agent,
            agent_company,
            "old-agent-key",
            &legacy_braced_principal,
        ),
        (
            active_agent,
            agent_company,
            "second-agent-key",
            &legacy_simple_principal,
        ),
        (
            archived_agent,
            archived_company,
            "archived-agent-key",
            &admin_principal,
        ),
        (
            non_admin_agent,
            agent_company,
            "non-admin-agent-key",
            &member_principal,
        ),
    ] {
        store
            .insert_agent_key(agent_id, company_id, token, &sha256_hex(token), responsible)
            .await
            .unwrap();
    }
    let revoked_key = store
        .insert_agent_key(
            revoked_agent,
            revoked_company,
            "revoked",
            &sha256_hex("revoked-agent-key"),
            &admin_principal,
        )
        .await
        .unwrap();
    store.revoke_agent_key(revoked_key).await.unwrap();
    for (company, token) in [
        (board_company, "old-board-key"),
        (archived_company, "archived-board-key"),
    ] {
        store
            .create_board_key(
                admin,
                Some(company),
                token,
                &sha256_hex(token),
                None,
                None,
                None,
            )
            .await
            .unwrap();
    }
    let archived = store
        .ensure_membership(archived_company, "user", &admin_principal, Some("viewer"))
        .await
        .unwrap();
    // Written directly: today's archive call needs later tables.
    sqlx::query("UPDATE company_memberships SET status = 'archived' WHERE id = ?")
        .bind(archived["id"].as_str().unwrap())
        .execute(store.pool())
        .await
        .unwrap();
    let archived_before = store
        .find_membership(archived_company, "user", &admin_principal)
        .await
        .unwrap()
        .unwrap();

    store.migrate().await.unwrap();
    let router = router(&store);
    let mut answers = Vec::new();
    for (uri, token) in [
        (format!("/api/agents/{active_agent}"), "old-agent-key"),
        (format!("/api/companies/{board_company}"), "old-board-key"),
        (
            format!("/api/companies/{board_company}/members"),
            "old-board-key",
        ),
        (
            format!("/api/agents/{archived_agent}"),
            "archived-agent-key",
        ),
        (
            format!("/api/companies/{archived_company}"),
            "archived-board-key",
        ),
        (
            format!("/api/agents/{non_admin_agent}"),
            "non-admin-agent-key",
        ),
    ] {
        let (status, _) = call(&router, "GET", &uri, Some(token), None).await;
        answers.push(status);
    }
    assert_eq!(
        answers,
        [
            StatusCode::OK,
            StatusCode::OK,
            StatusCode::OK,
            StatusCode::FORBIDDEN,
            StatusCode::NOT_FOUND,
            StatusCode::FORBIDDEN
        ]
    );
    for company in [agent_company, board_company] {
        let membership = store
            .find_membership(company, "user", &admin_principal)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(membership["status"], "active");
        assert_eq!(membership["membershipRole"], "owner");
    }
    assert_eq!(
        store
            .find_membership(archived_company, "user", &admin_principal)
            .await
            .unwrap(),
        Some(archived_before)
    );
    assert!(
        store
            .find_membership(agent_company, "user", &member_principal)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .find_membership(revoked_company, "user", &admin_principal)
            .await
            .unwrap()
            .is_none()
    );
}

async fn approve_budget(router: &Router, approval_id: Uuid) {
    let (status, body) = call(
        router,
        "POST",
        &format!("/api/approvals/{approval_id}/approve"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn pause_marker(store: &Store, agent_id: Uuid) -> (Option<String>, Option<String>) {
    sqlx::query_as("SELECT pause_reason, paused_at FROM agents WHERE id = ?")
        .bind(agent_id.to_string())
        .fetch_one(store.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn migration_0058_only_backfills_pending_same_company_budget_pauses() {
    let store = store_at_0057().await;
    let company = store.create_company("Budget", "BUD").await.unwrap().id;
    let other_company = store.create_company("Other", "OTH").await.unwrap().id;
    let budget_agent = agent(&store, company, "Budget paused").await;
    let manual_agent = agent(&store, company, "Manually paused").await;
    for id in [budget_agent, manual_agent] {
        store
            .set_agent_status(id, AgentStatus::Paused)
            .await
            .unwrap();
    }
    let pending = store
        .create_approval(
            company,
            ApprovalType::BudgetOverrideRequired,
            Some(budget_agent),
            None,
            &json!({}),
        )
        .await
        .unwrap();
    let decided = store
        .create_approval(
            company,
            ApprovalType::BudgetOverrideRequired,
            Some(manual_agent),
            None,
            &json!({}),
        )
        .await
        .unwrap();
    sqlx::query("UPDATE approvals SET status = 'approved' WHERE id = ?")
        .bind(decided.id.to_string())
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO approvals (id, company_id, type, requested_by_agent_id, created_at, updated_at)
                 VALUES (?, ?, 'budget_override_required', ?, ?, ?)")
        .bind(Uuid::new_v4().to_string()).bind(other_company.to_string()).bind(manual_agent.to_string())
        .bind(STAMP).bind(STAMP).execute(store.pool()).await.unwrap();

    store.migrate().await.unwrap();
    approve_budget(&router(&store), pending.id).await;
    let paused = store.get_agent(manual_agent).await.unwrap();
    assert_eq!(paused.status, AgentStatus::Paused);
    assert_eq!(pause_marker(&store, manual_agent).await, (None, None));
    assert_eq!(
        store.get_agent(budget_agent).await.unwrap().status,
        AgentStatus::Idle
    );
}

#[tokio::test]
async fn unchanged_status_patch_preserves_budget_pause_until_approval() {
    let store = Store::connect_memory().await.unwrap();
    let company = store.create_company("Budget", "BUD").await.unwrap().id;
    let agent_id = agent(&store, company, "Worker").await;
    store
        .pause_agent_for_budget(company, agent_id)
        .await
        .unwrap();
    let before = pause_marker(&store, agent_id).await;
    let pending = store
        .create_approval(
            company,
            ApprovalType::BudgetOverrideRequired,
            Some(agent_id),
            None,
            &json!({}),
        )
        .await
        .unwrap();
    let router = router(&store);
    let (status, body) = call(
        &router,
        "PATCH",
        &format!("/api/agents/{agent_id}"),
        None,
        Some(json!({"status": "paused"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let after = pause_marker(&store, agent_id).await;
    approve_budget(&router, pending.id).await;
    let approved = store.get_agent(agent_id).await.unwrap();
    assert_eq!((approved.status, after), (AgentStatus::Idle, before));
}
