//! W3-22 store ops: gateway sessions, invocations +
//! idempotency, action requests (+ sign/resolve/claim),
//! call events + audit feed page query, run gateway context.
//! In-memory only (`Store::connect_memory`).

use std::future::Future;

use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::{
    ActionRequestResolvePatch, AuditFeedFilter, InvocationPatch, NewToolActionRequest,
    NewToolCallEvent, NewToolGatewaySession, NewToolInvocation, Store,
};
use paperclip_domain::{AdapterType, AgentRole};
use serde_json::json;
use uuid::Uuid;

macro_rules! db_test {
    ($name:ident, $body:block) => {
        #[test]
        fn $name() {
            run(async $body)
        }
    };
}

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const AT: &str = "2026-06-01T12:00:00.000Z";

async fn store() -> Store {
    Store::connect_memory().await.expect("in-memory store")
}

async fn seed_company(store: &Store) -> Uuid {
    let slug = format!("acme-{}", &Uuid::new_v4().to_string()[..8]);
    store
        .create_company("Acme", &slug)
        .await
        .expect("seed company")
        .id
}

async fn seed_agent(store: &Store, cid: Uuid) -> Uuid {
    store
        .create_agent(
            cid,
            "Agent A",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter"),
            &json!({}),
            None,
            false,
        )
        .await
        .expect("agent")
        .id
}

async fn seed_run(
    store: &Store,
    cid: Uuid,
    agent: Uuid,
    status: &str,
    snapshot: serde_json::Value,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, status, context_snapshot, created_at, updated_at) VALUES (?, ?, ?, 'company', ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(cid.to_string())
    .bind(agent.to_string())
    .bind(status)
    .bind(snapshot.to_string())
    .bind(AT)
    .bind(AT)
    .execute(store.pool())
    .await
    .expect("seed run");
    id
}

fn new_session(cid: Uuid, agent: Uuid, run: Uuid, hash: &str) -> NewToolGatewaySession {
    NewToolGatewaySession {
        company_id: cid,
        agent_id: agent,
        run_id: run,
        issue_id: None,
        project_id: None,
        gateway_id: None,
        gateway_token_id: None,
        gateway_public_id: None,
        client_subject_type: None,
        client_subject_id: None,
        client_name: None,
        mcp_session_id: None,
        correlation_id: None,
        created_by_user_id: None,
        token_hash: hash.to_owned(),
        expires_at: "2030-01-01T00:00:00Z".to_owned(),
    }
}

fn new_invocation(cid: Uuid, tool_name: &str, key: Option<&str>) -> NewToolInvocation {
    NewToolInvocation {
        company_id: cid,
        idempotency_key: key.map(str::to_owned),
        actor_type: "agent".to_owned(),
        actor_id: Some("agent-1".to_owned()),
        agent_id: None,
        issue_id: None,
        run_id: None,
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
        connection_id: None,
        catalog_entry_id: None,
        catalog_version_hash: None,
        catalog_schema_hash: None,
        provider_type: None,
        application_key: None,
        upstream_tool_name: None,
        risk_level: Some("write".to_owned()),
        tool_name: tool_name.to_owned(),
        arguments_hash: Some("abc123".to_owned()),
        arguments_summary: Some(json!({ "summary": "x", "redactedFields": [] })),
        policy_decision: Some("allow".to_owned()),
        matched_policy_ids: json!([]),
        policy_explanation: None,
        credential_scope_summary: None,
        header_policy_summary: None,
        approval_state: "not_required".to_owned(),
        status: "authorized".to_owned(),
        error_code: None,
        error_message: None,
        started_at: None,
        completed_at: None,
    }
}

fn new_event(cid: Uuid, event_type: &str, outcome: &str) -> NewToolCallEvent {
    NewToolCallEvent {
        company_id: cid,
        event_type: event_type.to_owned(),
        actor_type: "agent".to_owned(),
        actor_id: Some("agent-1".to_owned()),
        agent_id: None,
        run_id: None,
        issue_id: None,
        gateway_id: None,
        gateway_token_id: None,
        gateway_public_id: None,
        client_subject_type: None,
        client_subject_id: None,
        client_name: None,
        mcp_session_id: None,
        correlation_id: None,
        application_id: None,
        connection_id: None,
        catalog_entry_id: None,
        invocation_id: None,
        action_request_id: None,
        runtime_slot_id: None,
        tool_name: Some("send_email".to_owned()),
        decision: None,
        matched_policy_ids: json!([]),
        reason_code: None,
        policy_explanation: None,
        credential_scope_summary: None,
        header_policy_summary: None,
        outcome: outcome.to_owned(),
        latency_ms: None,
        arguments_summary: None,
        request_hash: None,
        request_summary: None,
        result_hash: None,
        result_summary: None,
        result_size_bytes: None,
        redaction_plan: None,
        rate_limit_state: None,
        metadata: None,
        error_code: None,
        error_message: None,
    }
}

db_test!(session_insert_lookup_touch_revoke, {
    let store = store().await;
    let cid = seed_company(&store).await;
    let agent = seed_agent(&store, cid).await;
    let run = seed_run(&store, cid, agent, "running", json!({})).await;
    let inserted = store
        .insert_gateway_session(Uuid::new_v4(), &new_session(cid, agent, run, "hash-1"))
        .await
        .expect("insert session");
    assert!(inserted.revoked_at.is_none());
    assert!(inserted.last_used_at.is_none());

    let found = store
        .find_gateway_session_by_hash("hash-1")
        .await
        .expect("lookup");
    assert_eq!(found.expect("row").id, inserted.id);
    assert!(
        store
            .find_gateway_session_by_hash("missing")
            .await
            .expect("miss")
            .is_none()
    );

    store
        .touch_gateway_session(cid, inserted.id)
        .await
        .expect("touch");
    let touched = store
        .get_gateway_session_in_company(cid, inserted.id)
        .await
        .expect("get")
        .expect("row");
    assert!(touched.last_used_at.is_some());

    let revoked = store
        .revoke_gateway_session(cid, inserted.id)
        .await
        .expect("revoke")
        .expect("row");
    assert!(revoked.revoked_at.is_some());
    let revoked_again = store
        .revoke_gateway_session(cid, inserted.id)
        .await
        .expect("re-revoke");
    assert!(revoked_again.expect("row").revoked_at.is_some());
    assert!(
        store
            .revoke_gateway_session(cid, Uuid::new_v4())
            .await
            .expect("unknown")
            .is_none()
    );
});

db_test!(invocation_insert_patch_and_idempotency_unique, {
    let store = store().await;
    let cid = seed_company(&store).await;
    let inserted = store
        .insert_invocation(&new_invocation(cid, "send_email", Some("key-1")))
        .await
        .expect("insert invocation");
    assert_eq!(inserted.status, "authorized");
    assert_eq!(inserted.matched_policy_ids, json!([]));

    let found = store
        .find_invocation_by_idempotency_key(cid, "key-1")
        .await
        .expect("lookup");
    assert_eq!(found.expect("row").id, inserted.id);

    let dupe = store
        .insert_invocation(&new_invocation(cid, "send_email", Some("key-1")))
        .await;
    assert!(dupe.is_err(), "duplicate idempotency key must conflict");

    let patched = store
        .update_invocation(
            cid,
            inserted.id,
            &InvocationPatch {
                status: Some("failed".to_owned()),
                approval_state: Some("not_required".to_owned()),
                error_code: Some(Some("tool_error".to_owned())),
                error_message: Some(Some("boom".to_owned())),
                completed_at: Some(Some(AT.to_owned())),
                ..Default::default()
            },
        )
        .await
        .expect("patch")
        .expect("row");
    assert_eq!(patched.status, "failed");
    assert_eq!(patched.error_code.as_deref(), Some("tool_error"));
    assert_eq!(patched.completed_at.as_deref(), Some(AT));
});

db_test!(action_request_sign_resolve_claim, {
    let store = store().await;
    let cid = seed_company(&store).await;
    let invocation = store
        .insert_invocation(&new_invocation(cid, "danger_tool", None))
        .await
        .expect("invocation");
    let request = store
        .insert_action_request(&NewToolActionRequest {
            company_id: cid,
            invocation_id: invocation.id,
            issue_id: None,
            status: "pending".to_owned(),
            canonical_arguments_hash: "canon-hash".to_owned(),
            canonical_arguments_summary: json!({ "summary": "args", "redactedFields": [] }),
            requested_by_agent_id: None,
            requested_by_user_id: Some("user-1".to_owned()),
            expires_at: None,
        })
        .await
        .expect("action request");
    assert_eq!(request.status, "pending");
    assert!(request.signed_arguments.is_none());

    let signed = store
        .sign_action_request(
            cid,
            request.id,
            "signed-payload",
            Some("preview"),
            None,
            None,
        )
        .await
        .expect("sign");
    assert!(signed);
    let signed_row = store
        .get_action_request_in_company(cid, request.id)
        .await
        .expect("get")
        .expect("row");
    assert_eq!(
        signed_row.signed_arguments.as_deref(),
        Some("signed-payload")
    );
    assert_eq!(signed_row.preview_markdown.as_deref(), Some("preview"));

    let resolved = store
        .resolve_action_request(
            cid,
            request.id,
            &ActionRequestResolvePatch {
                status: Some("approved".to_owned()),
                decided_by_user_id: Some(Some("user-9".to_owned())),
                decided_at: Some(Some(AT.to_owned())),
                resolved_at: Some(Some(AT.to_owned())),
                ..Default::default()
            },
        )
        .await
        .expect("resolve")
        .expect("row");
    assert_eq!(resolved.status, "approved");
    assert_eq!(resolved.decided_by_user_id.as_deref(), Some("user-9"));

    let resigned = store
        .sign_action_request(cid, request.id, "late", None, None, None)
        .await
        .expect("sign after resolve");
    assert!(!resigned, "signing must be pending-guarded");

    assert!(
        store
            .claim_action_request_executing(cid, request.id)
            .await
            .expect("claim")
    );
    assert!(
        !store
            .claim_action_request_executing(cid, request.id)
            .await
            .expect("reclaim"),
        "claim must be approved-guarded"
    );

    let by_invocation = store
        .get_action_request_by_invocation(cid, invocation.id)
        .await
        .expect("by invocation");
    assert_eq!(by_invocation.expect("row").id, request.id);
    let listed = store
        .list_action_requests(cid, &ReadScope::System, "executing")
        .await
        .expect("list");
    assert_eq!(listed.len(), 1);
});

db_test!(call_events_feed_page_and_outcome_filter, {
    let store = store().await;
    let cid = seed_company(&store).await;
    let invocation = store
        .insert_invocation(&new_invocation(cid, "send_email", None))
        .await
        .expect("invocation");
    let mut linked = new_event(cid, "call_completed", "success");
    linked.invocation_id = Some(invocation.id);
    linked.decision = Some("allow".to_owned());
    store
        .insert_call_event(&linked)
        .await
        .expect("completed event");
    let mut denied = new_event(cid, "call_denied", "denied");
    denied.decision = Some("deny".to_owned());
    denied.reason_code = Some("deny_default".to_owned());
    store
        .insert_call_event(&denied)
        .await
        .expect("denied event");
    let mut discovery = new_event(cid, "discovery", "success");
    discovery.decision = Some("allow".to_owned());
    store
        .insert_call_event(&discovery)
        .await
        .expect("discovery event");

    let page = store
        .list_audit_feed_call_events(cid, &ReadScope::System, &AuditFeedFilter::default(), 10)
        .await
        .expect("feed");
    assert_eq!(page.len(), 2, "discovery events are not feed types");
    assert!(
        page.iter()
            .any(|row| row.inv_tool_name == Some("send_email".to_owned()))
    );

    let cursor = (
        page[0].event.created_at.clone(),
        page[0].event.id.to_string(),
    );
    let page2 = store
        .list_audit_feed_call_events(
            cid,
            &ReadScope::System,
            &AuditFeedFilter {
                cursor: Some(cursor),
                ..Default::default()
            },
            10,
        )
        .await
        .expect("feed page 2");
    assert_eq!(page2.len(), 1);
    assert_eq!(page2[0].event.id, page[1].event.id);

    let failed = store
        .list_audit_feed_call_events(
            cid,
            &ReadScope::System,
            &AuditFeedFilter {
                outcome_group: Some("failed".to_owned()),
                ..Default::default()
            },
            10,
        )
        .await
        .expect("failed filter");
    assert!(failed.is_empty());
    let blocked = store
        .list_audit_feed_call_events(
            cid,
            &ReadScope::System,
            &AuditFeedFilter {
                outcome_group: Some("blocked".to_owned()),
                ..Default::default()
            },
            10,
        )
        .await
        .expect("blocked filter");
    assert_eq!(blocked.len(), 1);
    assert_eq!(blocked[0].event.event_type, "call_denied");
});

db_test!(run_gateway_context_resolves_snapshot, {
    let store = store().await;
    let cid = seed_company(&store).await;
    let agent = seed_agent(&store, cid).await;
    let issue_id = Uuid::now_v7();
    let project = store
        .create_project(cid, None, "Proj", None)
        .await
        .expect("project");
    sqlx::query(
        "INSERT INTO issues (id, company_id, project_id, title, status, priority, created_at, updated_at) VALUES (?, ?, ?, 'T', 'todo', 'medium', ?, ?)",
    )
    .bind(issue_id.to_string())
    .bind(cid.to_string())
    .bind(project.id.to_string())
    .bind(AT)
    .bind(AT)
    .execute(store.pool())
    .await
    .expect("issue");
    let run = seed_run(
        &store,
        cid,
        agent,
        "running",
        json!({ "taskId": issue_id.to_string(), "projectId": project.id.to_string() }),
    )
    .await;
    let context = store
        .get_run_gateway_context(run)
        .await
        .expect("context")
        .expect("row");
    assert_eq!(context.company_id, cid);
    assert_eq!(context.agent_id, agent);
    assert_eq!(context.status, "running");
    assert_eq!(context.bound_issue_id, Some(issue_id));
    assert_eq!(context.snapshot_project_id, Some(project.id));
    assert!(
        store
            .get_run_gateway_context(Uuid::new_v4())
            .await
            .expect("missing")
            .is_none()
    );
});
