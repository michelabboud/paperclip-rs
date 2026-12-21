//! W3-14 store tests: stored-content deletion jobs
//! (migration 0078): dedupe/restart semantics, CAS writes,
//! claim ordering.
//! In-memory SQLite only (`Store::connect_memory`), created by
//! each test itself. Harness copied from tool_catalog_store.rs.

use std::future::Future;

use paperclip_db::{NewIssue, NewToolApplicationFull, Store};
use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
use serde_json::{Value, json};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const AT: &str = "2026-06-01T12:00:00.000Z";
const AT2: &str = "2026-06-02T12:00:00.000Z";

async fn setup(store: &Store, prefix: &str) -> (Uuid, Uuid) {
    let cid = store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id;
    let app = store
        .create_tool_application(
            cid,
            &NewToolApplicationFull {
                application_key: Some("app-1".to_owned()),
                name: "App".to_owned(),
                type_: "rest_api".to_owned(),
                status: "active".to_owned(),
                description: None,
                plugin_id: None,
                owner_agent_id: None,
                owner_user_id: None,
                metadata: "{}".to_owned(),
            },
        )
        .await
        .expect("create app");
    let conn_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tool_connections (id, company_id, application_id, name, uid, \
         transport, status, created_at, updated_at) \
         VALUES (?, ?, ?, 'Conn', ?, 'mcp_remote', 'active', ?, ?)",
    )
    .bind(conn_id.to_string())
    .bind(cid.to_string())
    .bind(app.id.to_string())
    .bind(format!("conn/{conn_id}"))
    .bind(AT)
    .bind(AT)
    .execute(store.pool())
    .await
    .expect("seed connection");
    (cid, conn_id)
}

#[test]
fn first_request_creates_and_second_requested_is_idempotent() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "DA").await;
        let (row, created) = store
            .request_connection_content_deletion(cid, conn, "user", Some("user-1"), "requested", AT)
            .await
            .expect("request");
        assert!(created);
        assert_eq!(row.status, "pending");
        assert_eq!(row.reason, "requested");
        assert_eq!(row.requested_at, AT);
        assert_eq!(row.attempts, 0);
        let progress: serde_json::Value =
            serde_json::from_str(&row.progress).expect("progress json");
        assert_eq!(progress["phase"], "invocations");
        assert_eq!(progress["waiting"], false);
        assert_eq!(progress["counts"]["toolCalls"], 0);

        let (again, created) = store
            .request_connection_content_deletion(
                cid,
                conn,
                "user",
                Some("user-1"),
                "requested",
                AT2,
            )
            .await
            .expect("second request");
        assert!(!created);
        assert_eq!(again.id, row.id);
        assert_eq!(again.requested_at, AT);
    });
}

#[test]
fn system_reason_upgrades_and_restart_preserves_counts() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "DB").await;
        let (row, _) = store
            .request_connection_content_deletion(cid, conn, "user", Some("user-1"), "requested", AT)
            .await
            .expect("request");
        // Seed progress counts, then restart with a system reason.
        let progress = json!({
            "phase": "runs", "waiting": false, "cursor": null, "runCursor": null,
            "currentRun": null, "pendingRuns": [],
            "counts": { "toolCalls": 7, "approvals": 0, "auditEvents": 0,
                        "appViews": 0, "runs": 3, "runsInProgress": 2,
                        "itemsInProgress": 5 },
        })
        .to_string();
        assert!(
            store
                .save_content_deletion_progress(row.id, AT, &progress, None, AT)
                .await
                .expect("save progress")
        );

        let (restarted, created) = store
            .request_connection_content_deletion(
                cid,
                conn,
                "system",
                None,
                "connection_removed",
                AT2,
            )
            .await
            .expect("restart");
        assert!(!created);
        assert_eq!(restarted.id, row.id);
        assert_eq!(restarted.reason, "connection_removed");
        assert_eq!(restarted.requested_at, AT2);
        let progress: serde_json::Value =
            serde_json::from_str(&restarted.progress).expect("progress json");
        assert_eq!(progress["phase"], "invocations");
        assert_eq!(progress["counts"]["toolCalls"], 7);
        assert_eq!(progress["counts"]["runs"], 3);
        assert_eq!(progress["counts"]["itemsInProgress"], 0);
        assert_eq!(progress["counts"]["runsInProgress"], 0);

        // A later requested re-request restarts in place but
        // keeps the system reason, refreshing requested_at.
        let (again, created) = store
            .request_connection_content_deletion(cid, conn, "user", Some("user-1"), "requested", AT)
            .await
            .expect("requested over system");
        assert!(!created);
        assert_eq!(again.reason, "connection_removed");
        assert_eq!(again.requested_at, AT);
    });
}

#[test]
fn partial_unique_blocks_second_pending_until_completed() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "DC").await;
        let (row, _) = store
            .request_connection_content_deletion(cid, conn, "user", Some("user-1"), "requested", AT)
            .await
            .expect("request");
        let dup = sqlx::query(
            "INSERT INTO tool_connection_content_deletions \
             (id, company_id, connection_id, requested_by_actor_type, requested_at, \
              created_at, updated_at) VALUES (?, ?, ?, 'user', ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(AT)
        .bind(AT)
        .bind(AT)
        .execute(store.pool())
        .await;
        assert!(
            dup.is_err(),
            "second pending must violate the partial unique"
        );

        let done_progress = json!({"phase": "done", "waiting": false}).to_string();
        assert!(
            store
                .save_content_deletion_progress(row.id, AT, &done_progress, None, AT)
                .await
                .expect("save done progress")
        );
        assert!(
            store
                .complete_content_deletion(row.id, AT, AT)
                .await
                .expect("complete")
        );
        let (next, created) = store
            .request_connection_content_deletion(
                cid,
                conn,
                "user",
                Some("user-1"),
                "requested",
                AT2,
            )
            .await
            .expect("request after completion");
        assert!(created);
        assert_ne!(next.id, row.id);
    });
}

#[test]
fn claim_due_respects_not_before_and_latest_orders() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "DD").await;
        let (row, _) = store
            .request_connection_content_deletion(cid, conn, "user", Some("user-1"), "requested", AT)
            .await
            .expect("request");
        assert!(
            store
                .fail_content_deletion(row.id, AT, "boom", AT)
                .await
                .expect("fail")
        );
        // Phase B OD-5: fail writes no not_before — due immediately.
        assert!(
            store
                .claim_due_content_deletions(10, AT)
                .await
                .expect("claim early")
                .iter()
                .any(|r| r.id == row.id)
        );
        let due = store
            .claim_due_content_deletions(10, AT2)
            .await
            .expect("claim due");
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].attempts, 1);
        assert_eq!(due[0].last_error.as_deref(), Some("boom"));
        assert_eq!(due[0].not_before, None);

        let latest = store
            .latest_connection_content_deletion(cid, conn)
            .await
            .expect("latest")
            .expect("row");
        assert_eq!(latest.id, row.id);
        assert!(
            store
                .latest_connection_content_deletion(cid, Uuid::new_v4())
                .await
                .expect("latest foreign")
                .is_none()
        );
    });
}

#[test]
fn cas_writes_reject_stale_expected() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "DE").await;
        let (row, _) = store
            .request_connection_content_deletion(cid, conn, "user", Some("user-1"), "requested", AT)
            .await
            .expect("request");
        assert!(
            !store
                .save_content_deletion_progress(row.id, AT2, "{}", None, AT2)
                .await
                .expect("save stale")
        );
        let done_progress = json!({"phase": "done", "waiting": false}).to_string();
        assert!(
            store
                .save_content_deletion_progress(row.id, AT, &done_progress, None, AT)
                .await
                .expect("save done progress")
        );
        assert!(
            !store
                .complete_content_deletion(row.id, AT2, AT2)
                .await
                .expect("complete stale")
        );
        assert!(
            store
                .complete_content_deletion(row.id, AT, AT2)
                .await
                .expect("complete fresh")
        );
        assert!(
            !store
                .complete_content_deletion(row.id, AT2, AT2)
                .await
                .expect("complete again")
        );
        let latest = store
            .latest_connection_content_deletion(cid, conn)
            .await
            .expect("latest")
            .expect("row");
        assert_eq!(latest.status, "completed");
        assert_eq!(latest.completed_at.as_deref(), Some(AT2));
        assert_eq!(latest.last_error, None);
    });
}

#[test]
fn fail_truncates_error_to_500() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "DF").await;
        let (row, _) = store
            .request_connection_content_deletion(cid, conn, "user", Some("user-1"), "requested", AT)
            .await
            .expect("request");
        let long = "x".repeat(600);
        assert!(
            store
                .fail_content_deletion(row.id, AT, &long, AT)
                .await
                .expect("fail")
        );
        let latest = store
            .latest_connection_content_deletion(cid, conn)
            .await
            .expect("latest")
            .expect("row");
        assert_eq!(latest.last_error.expect("error").chars().count(), 500);
        assert_eq!(latest.attempts, 1);
    });
}

// ---- Phase B scrub-op tests (S1-S5) ----

const BEFORE: &str = "2026-06-01T11:00:00.000Z";

async fn make_agent(store: &Store, cid: Uuid) -> Uuid {
    store
        .create_agent(
            cid,
            "Worker",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("create agent")
        .id
}

async fn make_issue(store: &Store, cid: Uuid, agent: Option<Uuid>) -> Uuid {
    store
        .create_issue(
            cid,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: "Issue".to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: agent,
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("create issue")
        .id
}

#[allow(clippy::too_many_arguments)]
async fn seed_run(
    store: &Store,
    cid: Uuid,
    agent: Uuid,
    issue: Option<Uuid>,
    status: &str,
    finished: bool,
    result_json: Option<&str>,
    snapshot: Option<&str>,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, \
         status, finished_at, result_json, context_snapshot, stdout_excerpt, \
         created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(cid.to_string())
    .bind(agent.to_string())
    .bind(if issue.is_some() { "issue" } else { "company" })
    .bind(issue.map(|u| u.to_string()))
    .bind(status)
    .bind(finished.then_some(BEFORE))
    .bind(result_json)
    .bind(snapshot)
    .bind(result_json.map(|_| "excerpt-secret"))
    .bind(BEFORE)
    .bind(BEFORE)
    .execute(store.pool())
    .await
    .expect("seed run");
    id
}

async fn seed_invocation(
    store: &Store,
    cid: Uuid,
    conn: Uuid,
    run: Option<Uuid>,
    issue: Option<Uuid>,
    status: &str,
    result_summary: Option<&str>,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tool_invocations (id, company_id, connection_id, run_id, issue_id, \
         tool_name, status, arguments_summary, result_summary, progress, error_message, \
         created_at, updated_at) VALUES (?, ?, ?, ?, ?, 'tool_a', ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(cid.to_string())
    .bind(conn.to_string())
    .bind(run.map(|u| u.to_string()))
    .bind(issue.map(|u| u.to_string()))
    .bind(status)
    .bind(Some(r#"{"summary":"args-secret"}"#))
    .bind(result_summary)
    .bind(Some(r#"{"pct":1}"#))
    .bind(Some("err-secret"))
    .bind(BEFORE)
    .bind(BEFORE)
    .execute(store.pool())
    .await
    .expect("seed invocation");
    id
}

#[allow(clippy::too_many_arguments)]
async fn seed_request(
    store: &Store,
    cid: Uuid,
    invocation: Uuid,
    issue: Option<Uuid>,
    interaction: Option<Uuid>,
    status: &str,
    canonical: &str,
    preview: Option<&str>,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tool_action_requests (id, company_id, invocation_id, issue_id, \
         interaction_id, status, canonical_arguments_hash, canonical_arguments_summary, \
         signed_arguments, preview_markdown, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, 'hash', ?, 'signed-secret', ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(cid.to_string())
    .bind(invocation.to_string())
    .bind(issue.map(|u| u.to_string()))
    .bind(interaction.map(|u| u.to_string()))
    .bind(status)
    .bind(canonical)
    .bind(preview)
    .bind(BEFORE)
    .bind(BEFORE)
    .execute(store.pool())
    .await
    .expect("seed request");
    id
}

async fn scalar_text(store: &Store, sql: &'static str, id: Uuid) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(sql)
        .bind(id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("scalar")
}

#[test]
fn stored_counts_seed_counts_live_and_bridge() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "DG").await;
        let agent = make_agent(&store, cid).await;
        let issue = make_issue(&store, cid, Some(agent)).await;
        let settled = seed_run(
            &store,
            cid,
            agent,
            Some(issue),
            "succeeded",
            true,
            Some(r#"{"summary":"r1"}"#),
            None,
        )
        .await;
        let running = seed_run(
            &store,
            cid,
            agent,
            Some(issue),
            "running",
            false,
            Some(r#"{"summary":"r2"}"#),
            None,
        )
        .await;
        let _inv_live = seed_invocation(
            &store,
            cid,
            conn,
            Some(running),
            Some(issue),
            "executing",
            Some(r#"{"summary":"live"}"#),
        )
        .await;
        let inv_done = seed_invocation(
            &store,
            cid,
            conn,
            Some(settled),
            Some(issue),
            "succeeded",
            Some(r#"{"summary":"done"}"#),
        )
        .await;
        let _inv_masked = seed_invocation(
            &store,
            cid,
            conn,
            Some(settled),
            Some(issue),
            "succeeded",
            Some(r#"{"summary":"","contentDeletedAt":"2026-06-01T00:00:00.000Z"}"#),
        )
        .await;
        let req = seed_request(
            &store,
            cid,
            inv_done,
            Some(issue),
            None,
            "pending",
            r#"{"summary":"q"}"#,
            None,
        )
        .await;
        let _req_masked = seed_request(
            &store,
            cid,
            inv_done,
            Some(issue),
            None,
            "pending",
            r#"{"summary":"","contentDeletedAt":"2026-06-01T00:00:00.000Z"}"#,
            None,
        )
        .await;
        // Bridge run: linked only via issue + snapshot request ids.
        let _bridge = seed_run(
            &store,
            cid,
            agent,
            Some(issue),
            "succeeded",
            true,
            Some(r#"{"text":"bridge"}"#),
            Some(&json!({ "toolActionRequestIds": [req.to_string()] }).to_string()),
        )
        .await;

        let counts = store
            .connection_stored_content_counts(cid, conn)
            .await
            .expect("counts");
        assert_eq!(counts.tool_calls, 2, "live + done, masked excluded");
        assert_eq!(counts.approvals, 1, "unmasked request only");
        assert_eq!(counts.app_views, 0);
        assert_eq!(counts.runs, 3, "settled + running + bridge");
        assert_eq!(counts.runs_in_progress, 1);
    });
}

#[test]
fn invocations_batch_masks_not_deletes() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "DH").await;
        let agent = make_agent(&store, cid).await;
        let issue = make_issue(&store, cid, Some(agent)).await;
        let settled = seed_run(
            &store,
            cid,
            agent,
            Some(issue),
            "succeeded",
            true,
            Some(r#"{"summary":"r"}"#),
            None,
        )
        .await;
        let inv = seed_invocation(
            &store,
            cid,
            conn,
            Some(settled),
            Some(issue),
            "succeeded",
            Some(r#"{"summary":"SECRET","sha256":"abc","sizeBytes":9}"#),
        )
        .await;
        let interaction = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO issue_thread_interactions (id, company_id, issue_id, kind, \
             payload, result, created_at, updated_at) VALUES (?, ?, ?, 'tool_approval', ?, ?, ?, ?)",
        )
        .bind(interaction.to_string())
        .bind(cid.to_string())
        .bind(issue.to_string())
        .bind(
            r#"{"detailsMarkdown":"SECRET","toolAction":{"previewMarkdown":"SECRET","argumentsSummaryJson":"{}"}}"#,
        )
        .bind(r#"{"toolAction":{"resultSummary":"SECRET","errorMessage":"e"}}"#)
        .bind(BEFORE)
        .bind(BEFORE)
        .execute(store.pool())
        .await
        .expect("seed interaction");
        let req = seed_request(
            &store,
            cid,
            inv,
            Some(issue),
            Some(interaction),
            "completed",
            r#"{"summary":"SECRET"}"#,
            Some("preview-secret"),
        )
        .await;
        let running = seed_run(
            &store,
            cid,
            agent,
            Some(issue),
            "running",
            false,
            Some(r#"{"summary":"live"}"#),
            None,
        )
        .await;
        let inv_live = seed_invocation(
            &store,
            cid,
            conn,
            Some(running),
            Some(issue),
            "executing",
            Some(r#"{"summary":"live-secret"}"#),
        )
        .await;

        let batch = store
            .scrub_invocations_batch(cid, conn, AT, AT, None)
            .await
            .expect("batch");
        assert_eq!(batch.cleared, 1);
        assert_eq!(batch.cleared_secondary, 1);
        assert!(
            batch.skipped >= 1,
            "live invocation skipped: {}",
            batch.skipped
        );

        // Row retained, masked, siblings preserved, stamp = deleted_at.
        let result = scalar_text(
            &store,
            "SELECT result_summary FROM tool_invocations WHERE id = ?",
            inv,
        )
        .await
        .expect("invocation retained");
        let parsed: Value = serde_json::from_str(&result).expect("json");
        assert_eq!(parsed["summary"], "");
        assert_eq!(parsed["contentDeletedAt"], AT);
        assert_eq!(parsed["sha256"], "abc");
        assert_eq!(parsed["sizeBytes"], 9);
        assert_eq!(
            scalar_text(
                &store,
                "SELECT progress FROM tool_invocations WHERE id = ?",
                inv
            )
            .await,
            None
        );
        assert_eq!(
            scalar_text(
                &store,
                "SELECT error_message FROM tool_invocations WHERE id = ?",
                inv
            )
            .await,
            None
        );
        // Live invocation untouched.
        let live = scalar_text(
            &store,
            "SELECT result_summary FROM tool_invocations WHERE id = ?",
            inv_live,
        )
        .await
        .expect("live retained");
        assert!(live.contains("live-secret"), "{live}");

        // Request scrubbed.
        let canonical = scalar_text(
            &store,
            "SELECT canonical_arguments_summary FROM tool_action_requests WHERE id = ?",
            req,
        )
        .await
        .expect("request retained");
        let parsed: Value = serde_json::from_str(&canonical).expect("json");
        assert_eq!(parsed["summary"], "");
        assert_eq!(parsed["contentDeletedAt"], AT);
        assert_eq!(
            scalar_text(
                &store,
                "SELECT preview_markdown FROM tool_action_requests WHERE id = ?",
                req
            )
            .await,
            None
        );
        assert_eq!(
            scalar_text(
                &store,
                "SELECT signed_arguments FROM tool_action_requests WHERE id = ?",
                req
            )
            .await,
            None
        );
        // Interaction scrubbed.
        let payload = scalar_text(
            &store,
            "SELECT payload FROM issue_thread_interactions WHERE id = ?",
            interaction,
        )
        .await
        .expect("interaction retained");
        assert!(!payload.contains("SECRET"), "{payload}");
        let result = scalar_text(
            &store,
            "SELECT result FROM issue_thread_interactions WHERE id = ?",
            interaction,
        )
        .await
        .expect("interaction result");
        assert!(!result.contains("SECRET"), "{result}");
    });
}

#[test]
fn events_and_audit_batches_mask_rows_retained() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "DI").await;
        let agent = make_agent(&store, cid).await;
        let issue = make_issue(&store, cid, Some(agent)).await;
        let settled = seed_run(
            &store,
            cid,
            agent,
            Some(issue),
            "succeeded",
            true,
            Some(r#"{"summary":"r"}"#),
            None,
        )
        .await;
        let inv = seed_invocation(
            &store,
            cid,
            conn,
            Some(settled),
            Some(issue),
            "succeeded",
            Some(r#"{"summary":"x"}"#),
        )
        .await;
        let event = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_call_events (id, company_id, event_type, connection_id, run_id, \
             invocation_id, arguments_summary, request_summary, result_summary, error_message, \
             created_at) VALUES (?, ?, 'tool_call', ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(event.to_string())
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(settled.to_string())
        .bind(inv.to_string())
        .bind(r#"{"summary":"SECRET"}"#)
        .bind(r#"{"summary":"SECRET"}"#)
        .bind(r#"{"summary":"SECRET"}"#)
        .bind("err-secret")
        .bind(BEFORE)
        .execute(store.pool())
        .await
        .expect("seed event");
        let audit = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_access_audit_events (id, company_id, connection_id, action, outcome, \
             details, created_at) VALUES (?, ?, ?, 'tool.call', 'succeeded', ?, ?)",
        )
        .bind(audit.to_string())
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(
            json!({
                "argumentsSummary": { "summary": "SECRET", "keep": 1 },
                "runId": settled.to_string(),
            })
            .to_string(),
        )
        .bind(BEFORE)
        .execute(store.pool())
        .await
        .expect("seed audit");

        let events = store
            .scrub_call_events_batch(cid, conn, AT, AT, None)
            .await
            .expect("events batch");
        assert_eq!(events.cleared, 1);
        let result = scalar_text(
            &store,
            "SELECT result_summary FROM tool_call_events WHERE id = ?",
            event,
        )
        .await
        .expect("event retained");
        let parsed: Value = serde_json::from_str(&result).expect("json");
        assert_eq!(parsed["summary"], "");
        assert_eq!(parsed["contentDeletedAt"], AT);
        assert_eq!(
            scalar_text(
                &store,
                "SELECT error_message FROM tool_call_events WHERE id = ?",
                event
            )
            .await,
            None
        );

        let audits = store
            .scrub_audit_events_batch(cid, conn, AT, AT, None)
            .await
            .expect("audit batch");
        assert_eq!(audits.cleared, 1);
        let details = scalar_text(
            &store,
            "SELECT details FROM tool_access_audit_events WHERE id = ?",
            audit,
        )
        .await
        .expect("audit retained");
        let parsed: Value = serde_json::from_str(&details).expect("json");
        assert_eq!(parsed["argumentsSummary"]["summary"], "");
        assert_eq!(parsed["argumentsSummary"]["contentDeletedAt"], AT);
        assert_eq!(parsed["argumentsSummary"]["keep"], 1);
    });
}

#[test]
fn delivered_results_masks_secret_and_skips_unsettled() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "DJ").await;
        let agent = make_agent(&store, cid).await;
        let issue = make_issue(&store, cid, Some(agent)).await;
        let inv = seed_invocation(
            &store,
            cid,
            conn,
            None,
            Some(issue),
            "succeeded",
            Some(r#"{"summary":"x"}"#),
        )
        .await;
        let req = seed_request(
            &store,
            cid,
            inv,
            Some(issue),
            None,
            "completed",
            r#"{"summary":"q"}"#,
            None,
        )
        .await;
        let snapshot = |req: Uuid| {
            json!({
                "toolActionRequestIds": [req.to_string()],
                "steps": [{ "actionRequestId": req.to_string(), "resultSummary": "SECRET" }],
            })
            .to_string()
        };
        let settled_run = seed_run(
            &store,
            cid,
            agent,
            Some(issue),
            "succeeded",
            true,
            None,
            Some(&snapshot(req)),
        )
        .await;
        let unsettled_run = seed_run(
            &store,
            cid,
            agent,
            Some(issue),
            "running",
            false,
            None,
            Some(&snapshot(req)),
        )
        .await;
        let seed_wake = |status: &'static str, payload: String| {
            let id = Uuid::now_v7();
            let fut = sqlx::query(
                "INSERT INTO agent_wakeup_requests (id, company_id, agent_id, source, payload, \
                 status, requested_at, created_at, updated_at) \
                 VALUES (?, ?, ?, 'test', ?, ?, ?, ?, ?)",
            )
            .bind(id.to_string())
            .bind(cid.to_string())
            .bind(agent.to_string())
            .bind(payload)
            .bind(status)
            .bind(BEFORE)
            .bind(BEFORE)
            .bind(BEFORE)
            .execute(store.pool());
            (id, fut)
        };
        let wake_done_payload = json!({
            "issueId": issue.to_string(),
            "toolActionRequestIds": [req.to_string()],
            "steps": [{ "actionRequestId": req.to_string(), "resultSummary": "SECRET" }],
        })
        .to_string();
        let (wake_done, fut) = seed_wake("completed", wake_done_payload);
        fut.await.expect("seed wake done");
        let (wake_queued, fut) = seed_wake("queued", snapshot(req));
        // Queued wake must carry issueId to be selected like TS.
        fut.await.expect("seed wake queued");
        let queued_payload = json!({
            "issueId": issue.to_string(),
            "toolActionRequestIds": [req.to_string()],
            "steps": [{ "actionRequestId": req.to_string(), "resultSummary": "SECRET" }],
        })
        .to_string();
        sqlx::query("UPDATE agent_wakeup_requests SET payload = ? WHERE id = ?")
            .bind(queued_payload)
            .bind(wake_queued.to_string())
            .execute(store.pool())
            .await
            .expect("fix queued payload");

        let batch = store
            .clear_delivered_results_batch(cid, conn, AT, None)
            .await
            .expect("delivered batch");
        assert_eq!(batch.skipped, 2, "unsettled run + queued wake");
        assert!(batch.done);

        let snap = scalar_text(
            &store,
            "SELECT context_snapshot FROM heartbeat_runs WHERE id = ?",
            settled_run,
        )
        .await
        .expect("settled snapshot");
        assert!(!snap.contains("SECRET"), "{snap}");
        assert!(snap.contains(&req.to_string()), "ids retained: {snap}");
        let unsettled_snap = scalar_text(
            &store,
            "SELECT context_snapshot FROM heartbeat_runs WHERE id = ?",
            unsettled_run,
        )
        .await
        .expect("unsettled snapshot");
        assert!(unsettled_snap.contains("SECRET"), "unsettled untouched");
        let done_payload = scalar_text(
            &store,
            "SELECT payload FROM agent_wakeup_requests WHERE id = ?",
            wake_done,
        )
        .await
        .expect("wake done payload");
        assert!(!done_payload.contains("SECRET"), "{done_payload}");
        let queued = scalar_text(
            &store,
            "SELECT payload FROM agent_wakeup_requests WHERE id = ?",
            wake_queued,
        )
        .await
        .expect("wake queued payload");
        assert!(queued.contains("SECRET"), "queued wake untouched");
    });
}

#[test]
fn run_events_page_and_finish_clean() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "DK").await;
        let agent = make_agent(&store, cid).await;
        let issue = make_issue(&store, cid, Some(agent)).await;
        let result_json = json!({
            "summary": "TOPSECRET",
            "nested": { "text": "NESTEDSECRET", "keep": 1 },
            "answer": {
                "schema": "paperclip.run_result.v1",
                "reportedWorkDisposition": "done",
                "blocker": { "scope": "issue", "detail": "DETAILSECRET" },
                "continuation": { "idempotencyKey": "idem-secret", "kind": "continue" },
            },
            "sessionId": "sess-1",
        })
        .to_string();
        let run_id = seed_run(
            &store,
            cid,
            agent,
            Some(issue),
            "succeeded",
            true,
            Some(&result_json),
            None,
        )
        .await;
        sqlx::query("UPDATE heartbeat_runs SET session_id_before = 'sess-1' WHERE id = ?")
            .bind(run_id.to_string())
            .execute(store.pool())
            .await
            .expect("set session before");
        let events: Vec<(String, &str, Option<&str>, Option<&str>)> = vec![
            (
                "aaaaaaaa-0000-0000-0000-000000000001".into(),
                "message",
                Some("hello-secret"),
                Some(r#"{"x":"SECRET"}"#),
            ),
            (
                "aaaaaaaa-0000-0000-0000-000000000002".into(),
                "lifecycle",
                Some("keep-me"),
                None,
            ),
            (
                "aaaaaaaa-0000-0000-0000-000000000003".into(),
                "item.completed",
                Some("usage-msg"),
                Some(r#"{"prpEvent":{"payload":{"kind":"usage"}}}"#),
            ),
            (
                "aaaaaaaa-0000-0000-0000-000000000004".into(),
                "native.foo",
                Some("keep-native"),
                None,
            ),
        ];
        for (seq, (eid, etype, msg, payload)) in events.iter().enumerate() {
            sqlx::query(
                "INSERT INTO heartbeat_run_events (id, company_id, run_id, agent_id, seq, \
                 event_type, message, payload, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(eid)
            .bind(cid.to_string())
            .bind(run_id.to_string())
            .bind(agent.to_string())
            .bind(seq as i64 + 1)
            .bind(etype)
            .bind(msg)
            .bind(payload)
            .bind(BEFORE)
            .execute(store.pool())
            .await
            .expect("seed run event");
        }
        let _ = conn;

        let page = store
            .scrub_run_events_page(cid, &run_id.to_string(), "")
            .await
            .expect("events page");
        assert_eq!(page.cleared, 1);
        assert!(page.done);
        let first = sqlx::query_scalar::<_, Option<String>>(
            "SELECT message FROM heartbeat_run_events WHERE id = 'aaaaaaaa-0000-0000-0000-000000000001'",
        )
        .fetch_one(store.pool())
        .await
        .expect("first event");
        assert_eq!(first, None, "content event masked");
        for (eid, _t, msg, _) in &events[1..] {
            let kept = sqlx::query_scalar::<_, Option<String>>(
                "SELECT message FROM heartbeat_run_events WHERE id = ?",
            )
            .bind(eid)
            .fetch_one(store.pool())
            .await
            .expect("kept event");
            assert_eq!(kept.as_deref(), *msg, "structural event {eid} retained");
        }

        let changed = store
            .finish_run_scrub(cid, &run_id.to_string(), AT2)
            .await
            .expect("finish");
        assert!(changed);
        let cleaned = scalar_text(
            &store,
            "SELECT result_json FROM heartbeat_runs WHERE id = ?",
            run_id,
        )
        .await
        .expect("result retained");
        let parsed: Value = serde_json::from_str(&cleaned).expect("json");
        assert!(parsed.get("summary").is_none(), "top-level text dropped");
        assert_eq!(parsed["nested"]["text"], "");
        assert_eq!(parsed["nested"]["keep"], 1);
        assert_eq!(parsed["contentDeletedAt"], AT2);
        assert_eq!(parsed["answerCopiesDeletedAt"], AT2);
        assert!(parsed.get("sessionId").is_none(), "session key stripped");
        let answer = &parsed["answer"];
        assert_eq!(answer["reportedWorkDisposition"], "done");
        assert_eq!(answer["blocker"]["scope"], "issue");
        assert_eq!(
            answer["blocker"]["detail"],
            "Removed because the connection data was deleted."
        );
        let idem = answer["continuation"]["idempotencyKey"]
            .as_str()
            .expect("hashed");
        assert!(idem.starts_with("sha256:") && idem.len() == 71, "{idem}");
        assert_eq!(answer["continuation"]["kind"], "continue");
        assert_eq!(
            scalar_text(
                &store,
                "SELECT stdout_excerpt FROM heartbeat_runs WHERE id = ?",
                run_id
            )
            .await,
            None
        );
        assert_eq!(
            scalar_text(
                &store,
                "SELECT session_id_before FROM heartbeat_runs WHERE id = ?",
                run_id
            )
            .await,
            None
        );
        // Second finish: nothing left to change.
        let changed2 = store
            .finish_run_scrub(cid, &run_id.to_string(), AT2)
            .await
            .expect("finish again");
        assert!(!changed2);
    });
}
