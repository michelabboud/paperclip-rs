//! W3-30 store tests: MCP Apps views table (migration 0101) +
//! tool-invocation progress save/list.
//! In-memory SQLite only (`Store::connect_memory`).

use std::future::Future;

use paperclip_db::{
    NewIssue, NewToolApplicationFull, NewToolConnection, NewToolInvocation, NewToolMcpAppView,
    Store,
};
use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const AT: &str = "2026-06-01T12:00:00.000Z";
const AT2: &str = "2026-06-01T12:01:00.000Z";
const CTX_A: &str = "{\"structuredContent\":null,\"text\":\"hello\"}";
const CTX_B: &str = "{\"structuredContent\":{\"k\":1},\"text\":\"bye\"}";

struct Fixture {
    store: Store,
    company: Uuid,
    user: Uuid,
    connection: Uuid,
    agent: Uuid,
    issue: Uuid,
    run: Uuid,
}

async fn fixture() -> Fixture {
    let store = Store::connect_memory().await.expect("memory store");
    let company = store
        .create_company("Apps Co", "AP30")
        .await
        .expect("company")
        .id;
    let user = store
        .create_user("owner", "ap-owner@x.io", None)
        .await
        .expect("user");
    let app = store
        .create_tool_application(
            company,
            &NewToolApplicationFull {
                application_key: Some("circleback".to_owned()),
                name: "Circleback".to_owned(),
                type_: "paperclip_plugin".to_owned(),
                status: "active".to_owned(),
                description: None,
                plugin_id: None,
                owner_agent_id: None,
                owner_user_id: None,
                metadata: "{}".to_owned(),
            },
        )
        .await
        .expect("application");
    let conn = store
        .create_tool_connection(
            company,
            &NewToolConnection {
                id: Uuid::now_v7(),
                application_id: app.id,
                application_to_create: None,
                name: "Circleback".to_owned(),
                uid: "conn/circleback".to_owned(),
                connection_kind: "managed".to_owned(),
                connection_purpose: "tool".to_owned(),
                ownership: "customer".to_owned(),
                transport: "mcp_remote".to_owned(),
                auth_kind: "oauth".to_owned(),
                credential_policy: "per_user".to_owned(),
                status: "active".to_owned(),
                enabled: true,
                agent_instructions: None,
                config: "{}".to_owned(),
                transport_config: "{}".to_owned(),
                credential_refs: "[]".to_owned(),
                credential_secret_refs: "[]".to_owned(),
                created_by_agent_id: None,
                created_by_user_id: Some("owner".to_owned()),
            },
        )
        .await
        .expect("connection");
    let agent = store
        .create_agent(
            company,
            "Worker",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &serde_json::json!({}),
            Some(&user.id.to_string()),
            false,
        )
        .await
        .expect("agent");
    let issue = store
        .create_issue(
            company,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: "Task".to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: Some(agent.id),
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("issue");
    let run = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, \
         status, responsible_user_id, created_at, updated_at) \
         VALUES (?, ?, ?, 'issue', ?, 'running', ?, ?, ?)",
    )
    .bind(run.to_string())
    .bind(company.to_string())
    .bind(agent.id.to_string())
    .bind(issue.id.to_string())
    .bind(user.id.to_string())
    .bind(AT)
    .bind(AT)
    .execute(store.pool())
    .await
    .expect("run row");
    Fixture {
        store,
        company,
        user: user.id,
        connection: conn.id,
        agent: agent.id,
        issue: issue.id,
        run,
    }
}

fn sample_view(fx: &Fixture, created_at: &str) -> NewToolMcpAppView {
    NewToolMcpAppView {
        company_id: fx.company,
        invocation_id: None,
        issue_id: Some(fx.issue),
        run_id: Some(fx.run),
        agent_id: Some(fx.agent),
        responsible_user_id: Some(fx.user.to_string()),
        connection_id: fx.connection,
        catalog_entry_id: None,
        application_name: "Circleback".to_owned(),
        tool_name: "Display meetings".to_owned(),
        upstream_tool_name: "DisplayMeetings".to_owned(),
        resource_uri: "ui://circleback/meetings.html".to_owned(),
        tool_input: "{\"q\":1}".to_owned(),
        tool_result: "{\"content\":[]}".to_owned(),
        model_context: None,
        model_context_updated_at: None,
        created_at: created_at.to_owned(),
    }
}

fn sample_invocation(fx: &Fixture, status: &str) -> NewToolInvocation {
    NewToolInvocation {
        company_id: fx.company,
        idempotency_key: None,
        actor_type: "agent".to_owned(),
        actor_id: Some(fx.agent.to_string()),
        agent_id: Some(fx.agent),
        issue_id: Some(fx.issue),
        run_id: Some(fx.run),
        execution_run_id: None,
        gateway_id: None,
        gateway_token_id: None,
        gateway_public_id: None,
        client_subject_type: None,
        client_subject_id: None,
        client_name: None,
        mcp_session_id: None,
        correlation_id: None,
        application_id: None,
        connection_id: Some(fx.connection),
        catalog_entry_id: None,
        catalog_version_hash: None,
        catalog_schema_hash: None,
        provider_type: Some("mcp_remote_http".to_owned()),
        application_key: None,
        upstream_tool_name: Some("DisplayMeetings".to_owned()),
        risk_level: None,
        tool_name: "Display meetings".to_owned(),
        arguments_hash: None,
        arguments_summary: None,
        policy_decision: None,
        matched_policy_ids: serde_json::json!([]),
        policy_explanation: None,
        credential_scope_summary: None,
        header_policy_summary: None,
        approval_state: "not_required".to_owned(),
        status: status.to_owned(),
        error_code: None,
        error_message: None,
        started_at: Some(AT.to_owned()),
        completed_at: None,
    }
}

#[test]
fn view_insert_get_list_and_context_cas() {
    run(async {
        let fx = fixture().await;
        let first = fx
            .store
            .insert_tool_mcp_app_view(&sample_view(&fx, AT))
            .await
            .expect("insert first");
        assert_eq!(first.application_name, "Circleback");
        assert_eq!(first.tool_input, "{\"q\":1}");
        assert_eq!(first.model_context, None);

        let second = fx
            .store
            .insert_tool_mcp_app_view(&sample_view(&fx, AT2))
            .await
            .expect("insert second");

        let got = fx
            .store
            .get_tool_mcp_app_view(fx.company, first.id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(got.upstream_tool_name, "DisplayMeetings");
        assert!(
            fx.store
                .get_tool_mcp_app_view(Uuid::new_v4(), first.id)
                .await
                .expect("cross-company get")
                .is_none()
        );

        // Newest-first at the store; the service reverses.
        let listed = fx
            .store
            .list_tool_mcp_app_views_for_issue(fx.company, fx.issue, 200)
            .await
            .expect("list");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, second.id);
        assert_eq!(listed[1].id, first.id);

        // Context CAS: first write changes, identical rewrite does not.
        assert!(
            fx.store
                .set_tool_mcp_app_view_model_context(fx.company, first.id, Some(CTX_A), Some(AT2))
                .await
                .expect("set context")
        );
        assert!(
            !fx.store
                .set_tool_mcp_app_view_model_context(fx.company, first.id, Some(CTX_A), Some(AT2))
                .await
                .expect("set same context")
        );
        // Clearing to null changes once, then is a no-op.
        assert!(
            fx.store
                .set_tool_mcp_app_view_model_context(fx.company, first.id, None, None)
                .await
                .expect("clear context")
        );
        assert!(
            !fx.store
                .set_tool_mcp_app_view_model_context(fx.company, first.id, None, None)
                .await
                .expect("clear again")
        );
        let cleared = fx
            .store
            .get_tool_mcp_app_view(fx.company, first.id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(cleared.model_context, None);
        assert_eq!(cleared.model_context_updated_at, None);

        // Run-context candidates: only rows with a context timestamp.
        fx.store
            .set_tool_mcp_app_view_model_context(fx.company, second.id, Some(CTX_B), Some(AT2))
            .await
            .expect("set second context");
        let contexts = fx
            .store
            .list_tool_mcp_app_view_contexts(fx.company, fx.issue, 3)
            .await
            .expect("contexts");
        assert_eq!(contexts.len(), 1);
        assert_eq!(contexts[0].id, second.id);
        assert_eq!(contexts[0].model_context.as_deref(), Some(CTX_B));
    });
}

#[test]
fn progress_save_guard_and_windows() {
    run(async {
        let fx = fixture().await;
        let running = fx
            .store
            .insert_invocation(&sample_invocation(&fx, "executing"))
            .await
            .expect("running invocation");
        sqlx::query("UPDATE tool_invocations SET created_at = ? WHERE id = ?")
            .bind(AT)
            .bind(running.id.to_string())
            .execute(fx.store.pool())
            .await
            .expect("stamp running created_at");
        let done_inv = fx
            .store
            .insert_invocation(&sample_invocation(&fx, "succeeded"))
            .await
            .expect("done invocation");
        sqlx::query(
            "UPDATE tool_invocations SET completed_at = ?, created_at = ?, started_at = ? \
             WHERE id = ?",
        )
        .bind(AT2)
        .bind(AT)
        .bind(AT)
        .bind(done_inv.id.to_string())
        .execute(fx.store.pool())
        .await
        .expect("finish invocation");

        // Save on running works; on finished refuses (TS guard).
        assert!(
            fx.store
                .save_tool_invocation_progress(
                    fx.company,
                    running.id,
                    "{\"progress\":1,\"total\":4,\"message\":null,\"updatedAt\":\"2026-06-01T12:00:00.000Z\"}",
                )
                .await
                .expect("save running")
        );
        assert!(
            !fx.store
                .save_tool_invocation_progress(fx.company, done_inv.id, "{\"progress\":4}")
                .await
                .expect("save finished")
        );
        assert!(
            !fx.store
                .save_tool_invocation_progress(Uuid::new_v4(), running.id, "{\"progress\":2}",)
                .await
                .expect("save cross-company")
        );

        // Windows: running since AT (inclusive), finished since AT2.
        let (running_rows, finished_rows) = fx
            .store
            .list_tool_call_progress_rows(fx.company, fx.issue, AT, AT2)
            .await
            .expect("progress rows");
        assert_eq!(running_rows.len(), 1);
        assert_eq!(running_rows[0].id, running.id);
        assert!(
            running_rows[0]
                .progress
                .as_deref()
                .is_some_and(|p| p.contains("\"progress\":1"))
        );
        assert_eq!(finished_rows.len(), 1);
        assert_eq!(finished_rows[0].id, done_inv.id);
        assert_eq!(finished_rows[0].progress, None);

        // Stale running window excludes the running row.
        let (stale_running, _) = fx
            .store
            .list_tool_call_progress_rows(fx.company, fx.issue, "2026-06-02T00:00:00.000Z", AT2)
            .await
            .expect("stale rows");
        assert!(stale_running.is_empty());
    });
}

#[test]
fn attribution_lookup_and_view_cascades() {
    run(async {
        let fx = fixture().await;
        let view = fx
            .store
            .insert_tool_mcp_app_view(&sample_view(&fx, AT))
            .await
            .expect("insert view");
        let invocation = fx
            .store
            .insert_invocation(&sample_invocation(&fx, "succeeded"))
            .await
            .expect("invocation");
        sqlx::query("UPDATE tool_mcp_app_views SET invocation_id = ? WHERE id = ?")
            .bind(invocation.id.to_string())
            .bind(view.id.to_string())
            .execute(fx.store.pool())
            .await
            .expect("link invocation");

        // Attribution: own comment matches; other author does not.
        let client_request_id = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO issue_comments (id, company_id, issue_id, author_user_id, \
             client_request_id, body, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'hi', ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(fx.company.to_string())
        .bind(fx.issue.to_string())
        .bind(fx.user.to_string())
        .bind(&client_request_id)
        .bind(AT)
        .bind(AT)
        .execute(fx.store.pool())
        .await
        .expect("comment row");
        let found = fx
            .store
            .find_issue_comment_for_attribution(
                fx.company,
                fx.issue,
                &client_request_id,
                &fx.user.to_string(),
            )
            .await
            .expect("attribution")
            .expect("comment");
        assert_eq!(found.1, AT);
        assert!(
            fx.store
                .find_issue_comment_for_attribution(
                    fx.company,
                    fx.issue,
                    &client_request_id,
                    "someone-else",
                )
                .await
                .expect("other author")
                .is_none()
        );

        // Invocation delete SET NULLs the view's invocation_id.
        sqlx::query("DELETE FROM tool_invocations WHERE id = ?")
            .bind(invocation.id.to_string())
            .execute(fx.store.pool())
            .await
            .expect("delete invocation");
        let after = fx
            .store
            .get_tool_mcp_app_view(fx.company, view.id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(after.invocation_id, None);

        // Run delete SET NULLs run_id; agent delete SET NULLs agent_id.
        sqlx::query("DELETE FROM heartbeat_runs WHERE id = ?")
            .bind(fx.run.to_string())
            .execute(fx.store.pool())
            .await
            .expect("delete run");
        let after = fx
            .store
            .get_tool_mcp_app_view(fx.company, view.id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(after.run_id, None);
        assert_eq!(after.agent_id, Some(fx.agent));

        // Connection count + purge (content-deletion support).
        assert_eq!(
            fx.store
                .count_tool_mcp_app_views_for_connection(fx.connection)
                .await
                .expect("count"),
            1
        );
        assert_eq!(
            fx.store
                .delete_tool_mcp_app_views_for_connection(fx.connection)
                .await
                .expect("purge"),
            1
        );

        // Issue delete CASCADEs remaining views.
        let mut view2_new = sample_view(&fx, AT);
        view2_new.run_id = None;
        let view2 = fx
            .store
            .insert_tool_mcp_app_view(&view2_new)
            .await
            .expect("insert view2");
        sqlx::query("DELETE FROM issues WHERE id = ?")
            .bind(fx.issue.to_string())
            .execute(fx.store.pool())
            .await
            .expect("delete issue");
        assert!(
            fx.store
                .get_tool_mcp_app_view(fx.company, view2.id)
                .await
                .expect("get after cascade")
                .is_none()
        );
    });
}
