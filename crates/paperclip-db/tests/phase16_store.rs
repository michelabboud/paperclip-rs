//! Phase 16 DB-half store tests (contract
//! `docs/plans/2026-12-09-phase16-contract.md` X1 pins 3/5
//! and X2 pins 1/6; migration 0042).
//!
//! In-memory SQLite only (`Store::connect_memory`), created
//! by each test itself. These pin store semantics: the X1
//! origin-intersection deny in the comment/status/resolve/
//! assign executor ops (after existence, before strict
//! staleness; claim replay precedes the deny; resolve
//! remove-id in-company deny with foreign no-op leniency),
//! and the X2 `secret_access_events` record/list roundtrip
//! (DESC order, company isolation, secret-delete cascade)
//! plus the agent-me binding/run-context readers.

use std::future::Future;

use paperclip_db::{NewIssue, NewSecret, NewSecretAccessEvent, Store};
use paperclip_domain::{AdapterType, Agent, AgentRole, Company, Issue, IssuePriority};
use serde_json::{Value, json};
use sqlx::Row as _;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const STAMP: &str = "2026-06-01T12:00:00.000Z";

async fn make_company(store: &Store, prefix: &str) -> Company {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
}

async fn make_agent(store: &Store, company_id: Uuid, name: &str) -> Agent {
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
        .expect("create agent")
}

async fn make_issue(store: &Store, company_id: Uuid, title: &str, agent: Option<Uuid>) -> Issue {
    make_issue_full(store, company_id, title, agent, None).await
}

async fn make_issue_full(
    store: &Store,
    company_id: Uuid,
    title: &str,
    agent: Option<Uuid>,
    user: Option<&str>,
) -> Issue {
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
                assignee_agent_id: agent,
                assignee_user_id: user.map(str::to_owned),
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("create issue")
}

async fn seed_run(store: &Store, company_id: Uuid, agent_id: Uuid, issue_id: Option<Uuid>) -> Uuid {
    let id = Uuid::now_v7();
    let snapshot = json!({ "paperclipSecrets": { "manifest": [] } }).to_string();
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, \
         context_snapshot, created_at, updated_at) VALUES (?, ?, ?, ?, ?, 'running', ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(agent_id.to_string())
    .bind(if issue_id.is_some() {
        "issue"
    } else {
        "company"
    })
    .bind(issue_id.map(|u| u.to_string()))
    .bind(snapshot)
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed run");
    id
}

async fn make_decision(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    issue_id: Uuid,
    run_id: Uuid,
    target_id: Uuid,
) -> Uuid {
    let decision = store
        .create_decision(
            paperclip_domain::new_id(),
            company_id,
            None,
            agent_id,
            issue_id,
            run_id,
            Some("rule-1"),
            "Choose",
            "body",
            &json!([{ "id": "approve", "label": "Approve", "effects": [] }]),
            None,
            "2999-01-01T00:00:00Z",
            None,
            "decision-spec-v1.deadbeef",
            &json!({}),
            "none",
            &json!({ "source": "test" }),
            &[target_id],
        )
        .await
        .expect("create decision");
    let decision_id = Uuid::parse_str(decision["id"].as_str().expect("id")).expect("uuid");
    store
        .claim_decision_decide(
            decision_id,
            "approve",
            &json!({}),
            "user-1",
            Some(&format!("decide-{}", Uuid::now_v7())),
            false,
            None,
            &json!({ "source": "test" }),
        )
        .await
        .expect("claim decide");
    decision_id
}

/// Seeded drift: rewrite an issue's assignee columns directly
/// (bypasses every op), mirroring the contract's drift setup.
async fn set_assignee(store: &Store, issue_id: Uuid, agent: Option<String>, user: Option<String>) {
    sqlx::query("UPDATE issues SET assignee_agent_id = ?, assignee_user_id = ? WHERE id = ?")
        .bind(agent)
        .bind(user)
        .bind(issue_id.to_string())
        .execute(store.pool())
        .await
        .expect("drift assignee");
}

fn assert_origin_deny(row: &Value, effect_type: &str) {
    assert_eq!(row["status"], json!("failed"), "{row}");
    assert_eq!(row["error"], json!("deny_decision_intersection"), "{row}");
    assert_eq!(row["effectType"], json!(effect_type), "{row}");
    assert_eq!(row["result"]["reason"], json!("deny_decision_intersection"));
    assert_eq!(row["result"]["userReason"], Value::Null);
    assert_eq!(
        row["result"]["originReason"],
        json!("origin_agent_not_assignee")
    );
}

#[test]
fn comment_origin_deny_before_strict_and_replay_holds() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "C1").await;
        let agent = make_agent(&store, company.id, "Origin").await;
        let other = make_agent(&store, company.id, "Other").await;
        let origin = make_issue(&store, company.id, "Origin issue", Some(agent.id)).await;
        let target = make_issue(&store, company.id, "Target", Some(agent.id)).await;
        let run_id = seed_run(&store, company.id, agent.id, Some(origin.id)).await;
        let decision_id =
            make_decision(&store, company.id, agent.id, origin.id, run_id, target.id).await;
        let details = json!({ "source": "test" });
        // Drift: target now belongs to another agent. A stale
        // strict stamp is also supplied — the deny must win
        // over the strict skip (deny-before-strict order).
        set_assignee(&store, target.id, Some(other.id.to_string()), None).await;
        let denied = store
            .execute_decision_comment_effect(
                decision_id,
                0,
                company.id,
                target.id,
                "hello",
                "user-1",
                run_id,
                "decision-effect:comment:0",
                Some("2000-01-01T00:00:00.000Z"),
                &details,
            )
            .await
            .expect("comment effect");
        assert_origin_deny(&denied, "comment_on_issue");
        assert_eq!(
            store
                .list_comments(target.id)
                .await
                .expect("comments")
                .len(),
            0
        );
        // Claim replay precedes the deny: restoring the origin
        // assignment does not re-execute the terminal row.
        set_assignee(&store, target.id, Some(agent.id.to_string()), None).await;
        let replay = store
            .execute_decision_comment_effect(
                decision_id,
                0,
                company.id,
                target.id,
                "hello again",
                "user-1",
                run_id,
                "decision-effect:comment:0",
                None,
                &details,
            )
            .await
            .expect("replay");
        assert_eq!(replay["id"], denied["id"]);
        assert_eq!(replay["status"], json!("failed"));
        assert_eq!(
            store
                .list_comments(target.id)
                .await
                .expect("comments")
                .len(),
            0
        );
    });
}

#[test]
fn status_origin_deny_preempts_strict_and_bad_status() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "S1").await;
        let agent = make_agent(&store, company.id, "Origin").await;
        let origin = make_issue(&store, company.id, "Origin issue", Some(agent.id)).await;
        let target = make_issue(&store, company.id, "Target", Some(agent.id)).await;
        let run_id = seed_run(&store, company.id, agent.id, Some(origin.id)).await;
        let decision_id =
            make_decision(&store, company.id, agent.id, origin.id, run_id, target.id).await;
        let details = json!({ "source": "test" });
        // User-assigned drift + stale stamp + bogus status:
        // the origin deny precedes both the strict check and
        // the bad-status validation, so this is a failed
        // row, not a skip and not an InvalidData error.
        set_assignee(&store, target.id, None, Some("user-7".to_owned())).await;
        let denied = store
            .execute_decision_status_effect(
                decision_id,
                0,
                company.id,
                target.id,
                "not_a_status",
                None,
                "user-1",
                run_id,
                "decision-effect:status:0",
                Some("2000-01-01T00:00:00.000Z"),
                &details,
            )
            .await
            .expect("status effect");
        assert_origin_deny(&denied, "update_issue_status");
        let status: String = sqlx::query_scalar("SELECT status FROM issues WHERE id = ?")
            .bind(target.id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("status");
        assert_eq!(status, "backlog");
    });
}

#[test]
fn assign_origin_deny_before_strict_and_assignee_existence() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "A1").await;
        let agent = make_agent(&store, company.id, "Origin").await;
        let origin = make_issue(&store, company.id, "Origin issue", Some(agent.id)).await;
        let target = make_issue(&store, company.id, "Target", Some(agent.id)).await;
        let run_id = seed_run(&store, company.id, agent.id, Some(origin.id)).await;
        let decision_id =
            make_decision(&store, company.id, agent.id, origin.id, run_id, target.id).await;
        let details = json!({ "source": "test" });
        // Unassigned drift + stale stamp: deny, not skip.
        set_assignee(&store, target.id, None, None).await;
        let denied = store
            .execute_decision_assign_effect(
                decision_id,
                0,
                company.id,
                target.id,
                Some(agent.id),
                None,
                None,
                "user-1",
                run_id,
                "decision-effect:assign:0",
                Some("2000-01-01T00:00:00.000Z"),
                &details,
            )
            .await
            .expect("assign effect");
        assert_origin_deny(&denied, "assign_issue");
        // Ghost assignee + drift: deny still precedes the
        // assignee-existence finish.
        let denied_ghost = store
            .execute_decision_assign_effect(
                decision_id,
                1,
                company.id,
                target.id,
                Some(Uuid::now_v7()),
                None,
                None,
                "user-1",
                run_id,
                "decision-effect:assign:1",
                None,
                &details,
            )
            .await
            .expect("assign ghost");
        assert_origin_deny(&denied_ghost, "assign_issue");
        let updated = store.get_issue(target.id).await.expect("target");
        assert_eq!(updated.assignee_agent_id, None);
    });
}

async fn seed_relation(store: &Store, company_id: Uuid, issue_id: Uuid, related_issue_id: Uuid) {
    sqlx::query(
        "INSERT INTO issue_relations (id, company_id, issue_id, related_issue_id, type, \
         created_by_user_id, created_at, updated_at) VALUES (?, ?, ?, ?, 'blocks', 'user-1', ?, ?)",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(company_id.to_string())
    .bind(issue_id.to_string())
    .bind(related_issue_id.to_string())
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed relation");
}

async fn incoming_blocker_ids(store: &Store, company_id: Uuid, target: Uuid) -> Vec<String> {
    let rows = sqlx::query(
        "SELECT issue_id FROM issue_relations \
         WHERE company_id = ? AND related_issue_id = ? AND type = 'blocks' \
         ORDER BY issue_id ASC",
    )
    .bind(company_id.to_string())
    .bind(target.to_string())
    .fetch_all(store.pool())
    .await
    .expect("incoming blockers");
    rows.iter()
        .map(|row| row.try_get::<String, _>("issue_id").expect("issue_id"))
        .collect()
}

#[test]
fn resolve_origin_deny_target_and_remove_id() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "R1").await;
        let agent = make_agent(&store, company.id, "Origin").await;
        let origin = make_issue(&store, company.id, "Origin issue", Some(agent.id)).await;
        let target = make_issue(&store, company.id, "Target", Some(agent.id)).await;
        let blocker = make_issue(&store, company.id, "Blocker", Some(agent.id)).await;
        let stray = make_issue(&store, company.id, "Stray", None).await;
        seed_relation(&store, company.id, blocker.id, target.id).await;
        seed_relation(&store, company.id, stray.id, target.id).await;
        let run_id = seed_run(&store, company.id, agent.id, Some(origin.id)).await;
        let decision_id =
            make_decision(&store, company.id, agent.id, origin.id, run_id, target.id).await;
        let details = json!({ "source": "test" });
        // In-company unassigned remove-id: deny, nothing
        // applied (both relations stay).
        let denied = store
            .execute_decision_resolve_blocker_effect(
                decision_id,
                0,
                company.id,
                target.id,
                &[stray.id],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("resolve effect");
        assert_origin_deny(&denied, "resolve_blocker");
        assert_eq!(
            incoming_blocker_ids(&store, company.id, target.id)
                .await
                .len(),
            2
        );
        // Target drift (unassigned) with an origin-assigned
        // remove-id: deny on the target arm, relations stay.
        set_assignee(&store, target.id, None, None).await;
        let denied_target = store
            .execute_decision_resolve_blocker_effect(
                decision_id,
                1,
                company.id,
                target.id,
                &[blocker.id],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("resolve target drift");
        assert_origin_deny(&denied_target, "resolve_blocker");
        assert_eq!(
            incoming_blocker_ids(&store, company.id, target.id)
                .await
                .len(),
            2
        );
    });
}

#[test]
fn resolve_foreign_remove_id_noop_executes() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "R2").await;
        let other_company = make_company(&store, "R3").await;
        let agent = make_agent(&store, company.id, "Origin").await;
        let origin = make_issue(&store, company.id, "Origin issue", Some(agent.id)).await;
        let target = make_issue(&store, company.id, "Target", Some(agent.id)).await;
        let blocker = make_issue(&store, company.id, "Blocker", Some(agent.id)).await;
        let foreign = make_issue(&store, other_company.id, "Foreign", None).await;
        seed_relation(&store, company.id, blocker.id, target.id).await;
        let run_id = seed_run(&store, company.id, agent.id, Some(origin.id)).await;
        let decision_id =
            make_decision(&store, company.id, agent.id, origin.id, run_id, target.id).await;
        let details = json!({ "source": "test" });
        // Cross-company + missing remove-ids are no-ops
        // (X16-3 leniency): the effect executes and the
        // unlisted blocker edge remains (reinserted).
        let missing = Uuid::now_v7();
        let executed = store
            .execute_decision_resolve_blocker_effect(
                decision_id,
                0,
                company.id,
                target.id,
                &[foreign.id, missing],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("resolve effect");
        assert_eq!(executed["status"], json!("executed"), "{executed}");
        assert_eq!(
            executed["result"]["removedBlockedByIssueIds"],
            json!([foreign.id.to_string(), missing.to_string()])
        );
        assert_eq!(
            incoming_blocker_ids(&store, company.id, target.id).await,
            vec![blocker.id.to_string()]
        );
    });
}

async fn make_secret(store: &Store, company_id: Uuid, name: &str) -> Uuid {
    let secret = store
        .create_secret_wide(NewSecret {
            company_id,
            name: name.to_owned(),
            key: None,
            scope: "company".to_owned(),
            ciphertext: "fake-ciphertext".to_owned(),
            created_by_user_id: Some("user-1".to_owned()),
            provider: None,
            description: None,
            external_ref: None,
            provider_config_id: None,
            owner_user_id: None,
            user_secret_definition_id: None,
            owner_agent_id: None,
            owner_project_id: None,
            owner_plugin_id: None,
            value_sha256: "fake-value-sha256".to_owned(),
            fingerprint_sha256: "fake-fingerprint".to_owned(),
        })
        .await
        .expect("create secret");
    secret.id
}

fn access_event(company_id: Uuid, secret_id: Uuid, consumer_id: &str) -> NewSecretAccessEvent {
    NewSecretAccessEvent {
        company_id,
        secret_id: Some(secret_id),
        user_secret_definition_id: None,
        secret_scope: "company".to_owned(),
        version: Some(1),
        provider: "local_encrypted".to_owned(),
        responsible_user_id: Some("user-1".to_owned()),
        credential_owner_user_id: None,
        credential_subject_type: None,
        credential_subject_id: None,
        actor_type: "agent".to_owned(),
        actor_id: Some("agent-1".to_owned()),
        consumer_type: "agent_api".to_owned(),
        consumer_id: consumer_id.to_owned(),
        config_path: None,
        issue_id: None,
        heartbeat_run_id: None,
        plugin_id: None,
        outcome: "success".to_owned(),
        error_code: None,
    }
}

#[test]
fn secret_access_event_record_list_roundtrip_desc() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "E1").await;
        let secret_id = make_secret(&store, company.id, "api-key").await;
        let mut recorded_ids = Vec::new();
        for index in 0..3 {
            let row = store
                .record_secret_access_event(&access_event(
                    company.id,
                    secret_id,
                    &format!("consumer-{index}"),
                ))
                .await
                .expect("record event");
            recorded_ids.push(row["id"].as_str().expect("id").to_owned());
            assert_eq!(row["companyId"], json!(company.id.to_string()));
            assert_eq!(row["secretId"], json!(secret_id.to_string()));
            assert_eq!(row["userSecretDefinitionId"], Value::Null);
            assert_eq!(row["secretScope"], json!("company"));
            assert_eq!(row["version"], json!(1));
            assert_eq!(row["provider"], json!("local_encrypted"));
            assert_eq!(row["responsibleUserId"], json!("user-1"));
            assert_eq!(row["actorType"], json!("agent"));
            assert_eq!(row["actorId"], json!("agent-1"));
            assert_eq!(row["consumerType"], json!("agent_api"));
            assert_eq!(row["consumerId"], json!(format!("consumer-{index}")));
            assert_eq!(row["configPath"], Value::Null);
            assert_eq!(row["outcome"], json!("success"));
            assert_eq!(row["errorCode"], Value::Null);
            assert!(row["createdAt"].as_str().is_some_and(|s| !s.is_empty()));
        }
        let listed = store
            .list_secret_access_events(company.id, secret_id)
            .await
            .expect("list events");
        assert_eq!(listed.len(), 3);
        let listed_ids: Vec<&str> = listed
            .iter()
            .map(|row| row["id"].as_str().expect("listed id"))
            .collect();
        let mut sorted = listed_ids.clone();
        sorted.sort_unstable();
        let mut expected = recorded_ids.clone();
        expected.sort_unstable();
        assert_eq!(sorted, expected);
        // DESC by (createdAt, id): consecutive pairs never ascend.
        for pair in listed.windows(2) {
            let left = (
                pair[0]["createdAt"].as_str().expect("createdAt"),
                pair[0]["id"].as_str().expect("id"),
            );
            let right = (
                pair[1]["createdAt"].as_str().expect("createdAt"),
                pair[1]["id"].as_str().expect("id"),
            );
            assert!(left >= right, "not DESC: {left:?} < {right:?}");
        }
    });
}

#[test]
fn secret_access_event_company_isolation_and_delete_cascade() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company_a = make_company(&store, "EA").await;
        let company_b = make_company(&store, "EB").await;
        let secret_a = make_secret(&store, company_a.id, "a-secret").await;
        let secret_b = make_secret(&store, company_b.id, "b-secret").await;
        store
            .record_secret_access_event(&access_event(company_a.id, secret_a, "consumer-a"))
            .await
            .expect("record a");
        store
            .record_secret_access_event(&access_event(company_b.id, secret_b, "consumer-b"))
            .await
            .expect("record b");
        // SQL company filter: cross-company pairs list nothing.
        assert!(
            store
                .list_secret_access_events(company_b.id, secret_a)
                .await
                .expect("list cross")
                .is_empty()
        );
        assert_eq!(
            store
                .list_secret_access_events(company_a.id, secret_a)
                .await
                .expect("list a")
                .len(),
            1
        );
        // Deleting the secret cascades its events (FK ON DELETE).
        store.delete_secret(secret_a).await.expect("delete secret");
        let remaining: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM secret_access_events WHERE secret_id = ?")
                .bind(secret_a.to_string())
                .fetch_one(store.pool())
                .await
                .expect("event count");
        assert_eq!(remaining, 0);
        assert!(
            store
                .list_secret_access_events(company_a.id, secret_a)
                .await
                .expect("list deleted")
                .is_empty()
        );
        // The other company's event is untouched.
        assert_eq!(
            store
                .list_secret_access_events(company_b.id, secret_b)
                .await
                .expect("list b")
                .len(),
            1
        );
    });
}

async fn seed_binding(
    store: &Store,
    company_id: Uuid,
    secret_id: Uuid,
    target_type: &str,
    target_id: Uuid,
    config_path: &str,
) -> String {
    let id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO company_secret_bindings (id, company_id, secret_id, target_type, \
         target_id, config_path, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(company_id.to_string())
    .bind(secret_id.to_string())
    .bind(target_type)
    .bind(target_id.to_string())
    .bind(config_path)
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed binding");
    id
}

#[test]
fn agent_binding_readers() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "G1").await;
        let other_company = make_company(&store, "G2").await;
        let agent = make_agent(&store, company.id, "Bound").await;
        let other_agent = make_agent(&store, company.id, "Unbound").await;
        let secret_id = make_secret(&store, company.id, "bound-secret").await;
        let own = seed_binding(
            &store,
            company.id,
            secret_id,
            "agent",
            agent.id,
            "env.API_KEY",
        )
        .await;
        seed_binding(
            &store,
            company.id,
            secret_id,
            "agent",
            other_agent.id,
            "env.OTHER",
        )
        .await;
        seed_binding(
            &store,
            company.id,
            secret_id,
            "plugin",
            agent.id,
            "access.plugin",
        )
        .await;
        let foreign_secret = make_secret(&store, other_company.id, "foreign-secret").await;
        let foreign = seed_binding(
            &store,
            other_company.id,
            foreign_secret,
            "agent",
            agent.id,
            "env.FOREIGN",
        )
        .await;
        // Direct half: only this agent's company-scoped rows.
        let direct = store
            .list_agent_secret_bindings(company.id, agent.id)
            .await
            .expect("agent bindings");
        assert_eq!(direct.len(), 1, "{direct:?}");
        assert_eq!(direct[0]["id"], json!(own));
        assert_eq!(direct[0]["targetType"], json!("agent"));
        assert_eq!(direct[0]["configPath"], json!("env.API_KEY"));
        // Manifest half: empty slice short-circuits; company
        // filter drops the foreign id; unknown ids absent.
        assert!(
            store
                .list_secret_bindings_by_ids(company.id, &[])
                .await
                .expect("empty ids")
                .is_empty()
        );
        let by_ids = store
            .list_secret_bindings_by_ids(
                company.id,
                &[own.clone(), foreign, Uuid::now_v7().to_string()],
            )
            .await
            .expect("bindings by ids");
        assert_eq!(by_ids.len(), 1, "{by_ids:?}");
        assert_eq!(by_ids[0]["id"], json!(own));
    });
}

#[test]
fn heartbeat_run_secret_context_reader() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "H1").await;
        let agent = make_agent(&store, company.id, "Runner").await;
        let run_id = seed_run(&store, company.id, agent.id, None).await;
        let context = store
            .get_heartbeat_run_secret_context(run_id)
            .await
            .expect("run context")
            .expect("context present");
        assert_eq!(context.0, company.id);
        assert_eq!(context.1, agent.id);
        assert_eq!(context.2, "running");
        let snapshot = context.3.expect("snapshot text");
        assert!(snapshot.contains("paperclipSecrets"), "{snapshot}");
        // Status is returned verbatim for the route recheck
        // (a queued run reads back "queued", never "running").
        sqlx::query("UPDATE heartbeat_runs SET status = 'queued' WHERE id = ?")
            .bind(run_id.to_string())
            .execute(store.pool())
            .await
            .expect("queue run");
        let queued = store
            .get_heartbeat_run_secret_context(run_id)
            .await
            .expect("run context")
            .expect("context present");
        assert_eq!(queued.2, "queued");
        // Absent run -> None.
        assert!(
            store
                .get_heartbeat_run_secret_context(Uuid::now_v7())
                .await
                .expect("missing run")
                .is_none()
        );
    });
}

/// Phase 16 X2 review MEDIUM-2: the run snapshot's
/// `paperclipSecrets` manifest is server-owned (no manifest
/// writer exists yet; the agent-me reader unions whatever
/// binding ids the snapshot lists). A forged top-level
/// `paperclipSecrets` key in an enqueue payload must be
/// stripped beside `executionPolicy`, or any future
/// payload-passthrough caller silently becomes a cross-agent
/// secret grant. Other payload keys survive.
#[test]
fn enqueue_strips_forged_paperclip_secrets() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "FS2").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let issue = make_issue(&store, company.id, "Task", Some(agent.id)).await;
        let run_row = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                Some(issue.id),
                "manual",
                None,
                &json!({
                    "paperclipSecrets": { "manifest": [{ "bindingId": "forged" }] },
                    "keep": 1,
                }),
                Some("forge-strip-secrets-1"),
                Some("user"),
                Some("user-1"),
            )
            .await
            .expect("enqueue");
        let snapshot = store
            .get_run_context_snapshot(run_row.id)
            .await
            .expect("snapshot")
            .expect("present");
        assert!(snapshot.get("paperclipSecrets").is_none(), "{snapshot}");
        assert_eq!(snapshot["keep"], 1);
        let payload_text: String =
            sqlx::query_scalar("SELECT payload FROM agent_wakeup_requests WHERE run_id = ?")
                .bind(run_row.id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("wakeup payload");
        let payload: Value = serde_json::from_str(&payload_text).expect("payload json");
        assert!(payload.get("paperclipSecrets").is_none(), "{payload}");
        assert_eq!(payload["keep"], 1);
    });
}
