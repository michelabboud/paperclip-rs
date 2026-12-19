//! W2-42 store tests: issue recovery actions (migration 0075).
//! In-memory SQLite only (`Store::connect_memory`), created by
//! each test itself. Harness copied from phase13_store.rs.

use std::future::Future;

use paperclip_db::{
    NewIssue, ResolveIssueRecoveryAction, Store, StoreError, UpsertIssueRecoveryAction,
};
use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
use serde_json::{Value, json};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const STAMP: &str = "2026-06-01T12:00:00.000Z";

async fn make_company(store: &Store, prefix: &str) -> Uuid {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id
}

async fn make_agent(store: &Store, company_id: Uuid) -> Uuid {
    store
        .create_agent(
            company_id,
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

async fn make_issue(store: &Store, company_id: Uuid, title: &str) -> Uuid {
    store
        .create_issue(
            company_id,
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
        .expect("create issue")
        .id
}

fn base_input(company_id: Uuid, source_issue_id: Uuid) -> UpsertIssueRecoveryAction {
    UpsertIssueRecoveryAction {
        company_id,
        source_issue_id,
        recovery_issue_id: None,
        kind: "stranded_assigned_issue".to_owned(),
        owner_type: None,
        owner_agent_id: None,
        owner_user_id: None,
        previous_owner_agent_id: None,
        return_owner_agent_id: None,
        cause: "test_cause".to_owned(),
        fingerprint: "fp-1".to_owned(),
        evidence: Some(json!({ "runId": "hint" })),
        evidence_on_create: None,
        next_action: "Manual review".to_owned(),
        wake_policy: None,
        monitor_policy: None,
        max_attempts: None,
        timeout_at: None,
        last_attempt_at: None,
        attempt_count: None,
        supersede_on_identity_change: false,
        create_only: false,
        preserve_existing_owner: false,
    }
}

async fn row_count(store: &Store, source_issue_id: Uuid) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM issue_recovery_actions WHERE source_issue_id = ?",
    )
    .bind(source_issue_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("count")
}

#[test]
fn insert_defaults_and_projection_shape() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "RA").await;
        let issue = make_issue(&store, cid, "Stuck").await;
        let mut input = base_input(cid, issue);
        input.evidence_on_create = Some(json!({ "extra": true }));
        let saved = store
            .upsert_source_scoped_recovery_action(&input)
            .await
            .expect("upsert");
        assert_eq!(saved["status"], "active");
        assert_eq!(saved["ownerType"], "board");
        assert_eq!(saved["attemptCount"], 1);
        assert_eq!(saved["evidence"]["runId"], "hint");
        assert_eq!(saved["evidence"]["extra"], true);
        assert_eq!(saved["nextAction"], "Manual review");
        assert_eq!(saved["outcome"], Value::Null);
        assert_eq!(saved["companyId"], cid.to_string());
        assert_eq!(saved["sourceIssueId"], issue.to_string());
        let keys: Vec<&String> = saved.as_object().expect("object").keys().collect();
        assert_eq!(keys.len(), 26, "{keys:?}");
    });
}

#[test]
fn create_only_returns_existing() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "RB").await;
        let issue = make_issue(&store, cid, "Stuck").await;
        let mut input = base_input(cid, issue);
        input.create_only = true;
        let first = store
            .upsert_source_scoped_recovery_action(&input)
            .await
            .expect("first");
        input.next_action = "Changed".to_owned();
        let second = store
            .upsert_source_scoped_recovery_action(&input)
            .await
            .expect("second");
        assert_eq!(first["id"], second["id"]);
        assert_eq!(second["attemptCount"], 1);
        assert_eq!(second["nextAction"], "Manual review");
        assert_eq!(row_count(&store, issue).await, 1);
    });
}

#[test]
fn upsert_replaces_and_increments() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "RC").await;
        let agent = make_agent(&store, cid).await;
        let issue = make_issue(&store, cid, "Stuck").await;
        let mut input = base_input(cid, issue);
        input.owner_agent_id = Some(agent);
        let first = store
            .upsert_source_scoped_recovery_action(&input)
            .await
            .expect("first");
        assert_eq!(first["ownerType"], "agent");
        input.owner_agent_id = None;
        input.evidence = Some(json!({ "runId": "second" }));
        let second = store
            .upsert_source_scoped_recovery_action(&input)
            .await
            .expect("second");
        assert_eq!(first["id"], second["id"]);
        assert_eq!(second["attemptCount"], 2);
        assert_eq!(second["ownerType"], "board");
        assert_eq!(second["evidence"]["runId"], "second");
    });
}

#[test]
fn preserve_merges_evidence_and_keeps_owner() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "RD").await;
        let agent = make_agent(&store, cid).await;
        let issue = make_issue(&store, cid, "Stuck").await;
        let mut input = base_input(cid, issue);
        input.owner_agent_id = Some(agent);
        input.evidence = Some(json!({ "a": 1 }));
        store
            .upsert_source_scoped_recovery_action(&input)
            .await
            .expect("first");
        input.owner_agent_id = None;
        input.preserve_existing_owner = true;
        input.evidence = Some(json!({ "b": 2 }));
        input.next_action = "Ignored".to_owned();
        let saved = store
            .upsert_source_scoped_recovery_action(&input)
            .await
            .expect("second");
        assert_eq!(saved["ownerType"], "agent");
        assert_eq!(saved["ownerAgentId"], agent.to_string());
        assert_eq!(saved["nextAction"], "Manual review");
        assert_eq!(saved["evidence"]["a"], 1);
        assert_eq!(saved["evidence"]["b"], 2);
        assert_eq!(saved["attemptCount"], 2);
    });
}

#[test]
fn supersede_cancels_prior_with_exact_note() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "RE").await;
        let issue = make_issue(&store, cid, "Stuck").await;
        let first = store
            .upsert_source_scoped_recovery_action(&base_input(cid, issue))
            .await
            .expect("first");
        let mut input = base_input(cid, issue);
        input.cause = "other_cause".to_owned();
        input.supersede_on_identity_change = true;
        let second = store
            .upsert_source_scoped_recovery_action(&input)
            .await
            .expect("supersede");
        assert_ne!(first["id"], second["id"]);
        assert_eq!(second["attemptCount"], 1);
        let prior: (String, String, Option<String>) = sqlx::query_as(
            "SELECT status, outcome, resolution_note FROM issue_recovery_actions WHERE id = ?",
        )
        .bind(first["id"].as_str().expect("id"))
        .fetch_one(store.pool())
        .await
        .expect("prior row");
        assert_eq!(prior.0, "cancelled");
        assert_eq!(prior.1, "cancelled");
        assert_eq!(
            prior.2.as_deref(),
            Some("A new failure with a different identity superseded this recovery action.")
        );
    });
}

#[test]
fn budget_escalates_at_max_with_exact_text() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "RF").await;
        let agent = make_agent(&store, cid).await;
        let issue = make_issue(&store, cid, "Stuck").await;
        let mut input = base_input(cid, issue);
        input.owner_agent_id = Some(agent);
        input.max_attempts = Some(Some(2));
        store
            .upsert_source_scoped_recovery_action(&input)
            .await
            .expect("first");
        let escalated = store
            .upsert_source_scoped_recovery_action(&input)
            .await
            .expect("second");
        assert_eq!(escalated["status"], "escalated");
        assert_eq!(escalated["ownerType"], "board");
        assert_eq!(escalated["ownerAgentId"], Value::Null);
        assert_eq!(escalated["previousOwnerAgentId"], agent.to_string());
        assert_eq!(escalated["outcome"], "escalated");
        assert_eq!(escalated["attemptCount"], 2);
        assert_eq!(
            escalated["evidence"]["recoveryBudget"]["state"],
            "exhausted"
        );
        assert_eq!(escalated["evidence"]["recoveryBudget"]["attemptsUsed"], 2);
        assert_eq!(
            escalated["nextAction"],
            "Automatic recovery exhausted after 2/2 attempts. Review the infrastructure failure and explicitly choose a replacement run or provider configuration."
        );
    });
}

#[test]
fn exhausted_identity_is_sticky() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "RG").await;
        let issue = make_issue(&store, cid, "Stuck").await;
        let mut input = base_input(cid, issue);
        input.max_attempts = Some(Some(1));
        store
            .upsert_source_scoped_recovery_action(&input)
            .await
            .expect("first");
        let escalated = store
            .upsert_source_scoped_recovery_action(&input)
            .await
            .expect("second");
        assert_eq!(escalated["status"], "escalated");
        input.evidence = Some(json!({ "runId": "changed" }));
        input.next_action = "New plan".to_owned();
        let again = store
            .upsert_source_scoped_recovery_action(&input)
            .await
            .expect("third");
        assert_eq!(again["id"], escalated["id"]);
        assert_eq!(again["evidence"]["runId"], "hint");
        assert_eq!(again["attemptCount"], 1);
    });
}

#[allow(clippy::too_many_arguments)]
async fn seed_recovery_row(
    store: &Store,
    cid: Uuid,
    issue: Uuid,
    cause: &str,
    status: &str,
    outcome: Option<&str>,
    resolution_note: Option<&str>,
    evidence: Value,
) -> Uuid {
    let id = Uuid::now_v7();
    let fingerprint = format!("fp-{cause}");
    sqlx::query(
        "INSERT INTO issue_recovery_actions (id, company_id, source_issue_id, kind, status, \
         owner_type, cause, fingerprint, evidence, next_action, attempt_count, outcome, \
         resolution_note, resolved_at, created_at, updated_at) \
         VALUES (?, ?, ?, 'stranded_assigned_issue', ?, 'agent', ?, ?, ?, 'Seeded', 1, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(cid.to_string())
    .bind(issue.to_string())
    .bind(status)
    .bind(cause)
    .bind(&fingerprint)
    .bind(evidence.to_string())
    .bind(outcome)
    .bind(resolution_note)
    .bind(if status == "resolved" || status == "cancelled" {
        Some(STAMP)
    } else {
        None
    })
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed recovery row");
    id
}

async fn seed_failed_run(store: &Store, cid: Uuid, agent: Uuid) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, \
         status, context_snapshot, created_at, updated_at) \
         VALUES (?, ?, ?, 'company', NULL, 'failed', '{}', ?, ?)",
    )
    .bind(id.to_string())
    .bind(cid.to_string())
    .bind(agent.to_string())
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed failed run");
    id
}

#[test]
fn settled_source_terminal_short_circuits() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "RH").await;
        let issue = make_issue(&store, cid, "Done").await;
        sqlx::query("UPDATE issues SET status = 'done' WHERE id = ?")
            .bind(issue.to_string())
            .execute(store.pool())
            .await
            .expect("mark done");
        let settled = seed_recovery_row(
            &store,
            cid,
            issue,
            "test_cause",
            "resolved",
            Some("restored"),
            Some("source_terminal"),
            json!({}),
        )
        .await;
        let mut input = base_input(cid, issue);
        input.fingerprint = "fp-test_cause".to_owned();
        let saved = store
            .upsert_source_scoped_recovery_action(&input)
            .await
            .expect("upsert");
        assert_eq!(saved["id"], settled.to_string());
        assert_eq!(row_count(&store, issue).await, 1);
    });
}

#[test]
fn active_batch_first_wins_and_empty_slice() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "RI").await;
        let issue_a = make_issue(&store, cid, "A").await;
        let issue_b = make_issue(&store, cid, "B").await;
        for issue in [issue_a, issue_b] {
            store
                .upsert_source_scoped_recovery_action(&base_input(cid, issue))
                .await
                .expect("upsert");
        }
        let map = store
            .list_active_recovery_actions(cid, &[issue_a, issue_b, issue_a])
            .await
            .expect("list");
        assert_eq!(map.len(), 2);
        assert!(map.contains_key(&issue_a));
        let empty = store
            .list_active_recovery_actions(cid, &[])
            .await
            .expect("empty");
        assert!(empty.is_empty());
        let foreign = store
            .list_active_recovery_actions(Uuid::new_v4(), &[issue_a])
            .await
            .expect("foreign");
        assert!(foreign.is_empty());
    });
}

#[test]
fn resolve_predicates_and_terminal_guard() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "RJ").await;
        let issue = make_issue(&store, cid, "Stuck").await;
        store
            .upsert_source_scoped_recovery_action(&base_input(cid, issue))
            .await
            .expect("upsert");
        let wrong = ResolveIssueRecoveryAction {
            company_id: cid,
            source_issue_id: issue,
            action_id: None,
            kind: None,
            cause: Some("nope".to_owned()),
            fingerprint: None,
            status: "resolved".to_owned(),
            outcome: "restored".to_owned(),
            resolution_note: None,
            source_terminal: false,
        };
        assert!(
            store
                .resolve_active_recovery_action(&wrong)
                .await
                .expect("resolve wrong")
                .is_none()
        );

        let mut terminal = wrong.clone();
        terminal.cause = Some("test_cause".to_owned());
        terminal.source_terminal = true;
        assert!(
            store
                .resolve_active_recovery_action(&terminal)
                .await
                .expect("resolve terminal-guard")
                .is_none()
        );

        let mut right = terminal.clone();
        right.source_terminal = false;
        let resolved = store
            .resolve_active_recovery_action(&right)
            .await
            .expect("resolve")
            .expect("resolved row");
        assert_eq!(resolved["status"], "resolved");
        assert_eq!(resolved["outcome"], "restored");
        assert!(resolved["resolvedAt"].as_str().is_some());
        assert!(
            store
                .resolve_active_recovery_action(&right)
                .await
                .expect("resolve again")
                .is_none()
        );
    });
}

#[test]
fn retained_holds_predicate_per_cause() {
    run(async {
        async fn holds_id(
            store: &Store,
            cid: Uuid,
            title: &str,
            cause: &str,
            status: &str,
            outcome: Option<&str>,
            evidence: Value,
        ) -> (Uuid, bool) {
            let issue = make_issue(store, cid, title).await;
            let id =
                seed_recovery_row(store, cid, issue, cause, status, outcome, None, evidence).await;
            let holds = store
                .list_recovery_actions_for_issue(cid, issue)
                .await
                .expect("holds");
            let held = holds
                .iter()
                .any(|row| row["id"].as_str() == Some(id.to_string().as_str()));
            (id, held)
        }

        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "RK").await;
        let agent = make_agent(&store, cid).await;
        let failed_run = seed_failed_run(&store, cid, agent).await;

        let (_, held) = holds_id(
            &store,
            cid,
            "Recon",
            "uncertain_provider_action",
            "resolved",
            Some("blocked"),
            json!({}),
        )
        .await;
        assert!(held, "reconciliation cause is a retained hold");

        let (_, held) = holds_id(
            &store,
            cid,
            "Replay",
            "ordinary_x",
            "active",
            None,
            json!({ "automaticRecovery": { "replay": "blocked" } }),
        )
        .await;
        assert!(held, "blocked replay evidence is a retained hold");

        let (_, held) = holds_id(
            &store,
            cid,
            "Restore",
            "ordinary_y",
            "active",
            None,
            json!({ "workspaceRestoreRecovery": { "schema": "paperclip.workspace-restore-recovery.v1" } }),
        )
        .await;
        assert!(held, "workspace restore evidence is a retained hold");

        let (_, held) = holds_id(
            &store,
            cid,
            "NativeOk",
            "native_workspace_sync_out_retry_exhausted",
            "active",
            None,
            json!({ "runId": failed_run.to_string() }),
        )
        .await;
        assert!(held, "native export with a failed run is a retained hold");

        let (_, held) = holds_id(
            &store,
            cid,
            "NativeNoRun",
            "native_workspace_sync_out_unrecoverable",
            "active",
            None,
            json!({ "runId": Uuid::new_v4().to_string() }),
        )
        .await;
        assert!(!held, "native export with an unknown run is not held");

        let (_, held) = holds_id(
            &store,
            cid,
            "Ordinary",
            "ordinary_z",
            "active",
            None,
            json!({}),
        )
        .await;
        assert!(!held, "ordinary active row is not a retained hold");
    });
}

#[test]
fn by_source_run_matches_and_limits() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "RL").await;
        let issue = make_issue(&store, cid, "Stuck").await;
        let run_id = Uuid::new_v4();
        let mut ids = Vec::new();
        for _ in 0..21 {
            let id = seed_recovery_row(
                &store,
                cid,
                issue,
                "native_provider_usage_limit",
                "resolved",
                Some("restored"),
                None,
                json!({ "runId": run_id.to_string() }),
            )
            .await;
            ids.push(id);
        }
        seed_recovery_row(
            &store,
            cid,
            issue,
            "native_provider_usage_limit",
            "resolved",
            Some("restored"),
            None,
            json!({ "runId": 42 }),
        )
        .await;

        let rows = store
            .list_recovery_actions_by_source_run(cid, issue, run_id, None)
            .await
            .expect("by run");
        assert_eq!(rows.len(), 20);

        let one = store
            .list_recovery_actions_by_source_run(cid, issue, run_id, Some(ids[3]))
            .await
            .expect("by run + id");
        assert_eq!(one.len(), 1);
        assert_eq!(one[0]["id"], ids[3].to_string());

        let none = store
            .list_recovery_actions_by_source_run(cid, issue, Uuid::new_v4(), None)
            .await
            .expect("unknown run");
        assert!(none.is_empty());
    });
}

#[test]
fn closed_sets_are_validated() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "RM").await;
        let issue = make_issue(&store, cid, "Stuck").await;
        let mut input = base_input(cid, issue);
        input.kind = "bogus_kind".to_owned();
        let err = store
            .upsert_source_scoped_recovery_action(&input)
            .await
            .expect_err("bogus kind");
        assert!(matches!(err, StoreError::InvalidData(ref what, _) if what == "kind"));

        let resolve = ResolveIssueRecoveryAction {
            company_id: cid,
            source_issue_id: issue,
            action_id: None,
            kind: None,
            cause: None,
            fingerprint: None,
            status: "resolved".to_owned(),
            outcome: "bogus_outcome".to_owned(),
            resolution_note: None,
            source_terminal: false,
        };
        let err = store
            .resolve_active_recovery_action(&resolve)
            .await
            .expect_err("bogus outcome");
        assert!(matches!(err, StoreError::InvalidData(ref what, _) if what == "outcome"));
    });
}

#[test]
fn exhausted_system_recovery_rewrites_next_action() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "RN").await;
        let issue = make_issue(&store, cid, "Stuck").await;
        let id = seed_recovery_row(
            &store,
            cid,
            issue,
            "workspace_validation",
            "active",
            None,
            None,
            json!({
                "workspaceRecovery": {},
                "systemRecovery": {
                    "schema": "paperclip.system-recovery.v1",
                    "policyVersion": 1,
                    "state": "exhausted",
                    "phase": "preserve_files",
                    "attempts": 3,
                    "retriesUsed": 0,
                    "preservationOperationIds": [],
                    "freshAttemptRunId": null,
                    "failure": {
                        "code": "provider_unavailable",
                        "retryClass": "retry_transient",
                        "evidenceFingerprint": "fp"
                    }
                }
            }),
        )
        .await;
        let active = store
            .get_active_recovery_action(cid, issue)
            .await
            .expect("get active")
            .expect("row");
        assert_eq!(active["id"], id.to_string());
        assert_eq!(
            active["nextAction"],
            "Paperclip could not recover the agent's saved files after 3 tries. Press Retry to try again; the agent will not repeat its work."
        );
    });
}
