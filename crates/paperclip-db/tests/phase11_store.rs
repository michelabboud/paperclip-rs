//! Phase 11 DB-half store tests (contract
//! `docs/plans/2026-12-09-phase11-contract.md` S1/S2/S3/S4/S6;
//! migrations 0029-0033).
//!
//! In-memory SQLite only (`Store::connect_memory`), created by
//! each test itself. Route-level gates (board-only writers,
//! trust redaction, flag checks) are server-lane tests; these
//! pin store semantics: trust stamps + forge strip, case
//! documents/labels, decision effect executions, the atomic
//! import materializer, and skill-policy OCC.

use std::collections::BTreeMap;
use std::future::Future;

use paperclip_db::{NewIssue, Store, StoreError};
use paperclip_domain::{AdapterType, Agent, AgentRole, Company, Issue, IssuePriority, IssueStatus};
use serde_json::{Value, json};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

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
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("create issue")
}

async fn seed_run(store: &Store, company_id: Uuid, agent_id: Uuid, issue_id: Option<Uuid>) -> Uuid {
    let id = Uuid::now_v7();
    let stamp = "2026-01-01T00:00:00.000Z";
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
    .bind(json!({ "origin": "test" }).to_string())
    .bind(stamp)
    .bind(stamp)
    .execute(store.pool())
    .await
    .expect("seed run");
    id
}

async fn seed_issue_document(store: &Store, company_id: Uuid, issue_id: Uuid, key: &str) -> Uuid {
    let id = Uuid::now_v7();
    let stamp = "2026-01-01T00:00:00.000Z";
    sqlx::query(
        "INSERT INTO documents (id, company_id, latest_body, created_at, updated_at) \
         VALUES (?, ?, 'body', ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(stamp)
    .bind(stamp)
    .execute(store.pool())
    .await
    .expect("seed document");
    sqlx::query(
        "INSERT INTO issue_documents (id, company_id, issue_id, document_id, key, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(company_id.to_string())
    .bind(issue_id.to_string())
    .bind(id.to_string())
    .bind(key)
    .bind(stamp)
    .bind(stamp)
    .execute(store.pool())
    .await
    .expect("seed issue document");
    id
}

async fn make_case(store: &Store, company_id: Uuid, agent_id: Uuid) -> Uuid {
    let (case, _) = store
        .create_case_upsert(
            company_id,
            &json!({
                "caseType": "incident",
                "key": "inc-1",
                "title": "Outage",
                "createdByAgentId": agent_id,
            }),
        )
        .await
        .expect("create case");
    Uuid::parse_str(case["id"].as_str().expect("case id")).expect("uuid")
}

#[test]
fn trust_setters_null_clear_and_stamp_scope() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "T11").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let project = store
            .create_project(company.id, None, "Proj", None)
            .await
            .expect("project");
        let issue = make_issue(&store, company.id, "Task", Some(agent.id)).await;
        // Null clears both policies (Phase 11 S1.6 widening).
        store
            .set_project_execution_policy(company.id, project.id, &json!({ "mode": "x" }))
            .await
            .expect("set project");
        let cleared = store
            .set_project_execution_policy(company.id, project.id, &Value::Null)
            .await
            .expect("clear project");
        assert_eq!(cleared, Value::Null);
        assert_eq!(
            store
                .get_project_execution_policy(project.id)
                .await
                .expect("get project"),
            None
        );
        store
            .set_issue_execution_policy(company.id, issue.id, &json!({ "mode": "y" }))
            .await
            .expect("set issue");
        store
            .set_issue_execution_policy(company.id, issue.id, &Value::Null)
            .await
            .expect("clear issue");
        assert_eq!(
            store
                .get_issue_execution_policy(issue.id)
                .await
                .expect("get issue"),
            None
        );
        // Non-object non-null stays InvalidData; cross-company
        // clear stays NotFound.
        let err = store
            .set_issue_execution_policy(company.id, issue.id, &json!("nope"))
            .await
            .expect_err("string policy");
        assert!(matches!(err, StoreError::InvalidData(_, _)), "{err:?}");
        let other = make_company(&store, "T12").await;
        let err = store
            .set_issue_execution_policy(other.id, issue.id, &Value::Null)
            .await
            .expect_err("cross-company clear");
        assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");

        // Stamp: running + company + agent scoped (S1.6).
        let run_id = seed_run(&store, company.id, agent.id, Some(issue.id)).await;
        store
            .stamp_run_execution_policy(
                company.id,
                agent.id,
                run_id,
                &json!({ "trustPreset": "low_trust_review" }),
            )
            .await
            .expect("stamp running");
        let snapshot = store
            .get_run_context_snapshot(run_id)
            .await
            .expect("snapshot")
            .expect("present");
        assert_eq!(
            snapshot["executionPolicy"]["trustPreset"],
            "low_trust_review"
        );
        assert_eq!(snapshot["origin"], "test");
        // Wrong agent / wrong company -> Conflict (inactive).
        let other_agent = make_agent(&store, company.id, "Other").await;
        let err = store
            .stamp_run_execution_policy(company.id, other_agent.id, run_id, &json!({}))
            .await
            .expect_err("wrong agent stamp");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
        let err = store
            .stamp_run_execution_policy(other.id, agent.id, run_id, &json!({}))
            .await
            .expect_err("wrong company stamp");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
        // Non-running run -> Conflict; missing run -> NotFound.
        sqlx::query("UPDATE heartbeat_runs SET status = 'succeeded' WHERE id = ?")
            .bind(run_id.to_string())
            .execute(store.pool())
            .await
            .expect("settle run");
        let err = store
            .stamp_run_execution_policy(company.id, agent.id, run_id, &json!({}))
            .await
            .expect_err("settled stamp");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
        let err = store
            .stamp_run_execution_policy(company.id, agent.id, Uuid::now_v7(), &json!({}))
            .await
            .expect_err("missing stamp");
        assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");
    });
}

#[test]
fn enqueue_strips_forged_execution_policy() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "FS").await;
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
                    "executionPolicy": { "forged": true },
                    "keep": 1,
                }),
                Some("forge-strip-1"),
                Some("user"),
                Some("user-1"),
            )
            .await
            .expect("enqueue");
        // Snapshot carries no forged key; other keys survive.
        let snapshot = store
            .get_run_context_snapshot(run_row.id)
            .await
            .expect("snapshot")
            .expect("present");
        assert!(snapshot.get("executionPolicy").is_none(), "{snapshot}");
        assert_eq!(snapshot["keep"], 1);
        // Wakeup payload is stripped too.
        let payload_text: String =
            sqlx::query_scalar("SELECT payload FROM agent_wakeup_requests WHERE run_id = ?")
                .bind(run_row.id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("wakeup payload");
        let payload: Value = serde_json::from_str(&payload_text).expect("payload json");
        assert!(payload.get("executionPolicy").is_none(), "{payload}");
        assert_eq!(payload["keep"], 1);
    });
}

#[test]
fn comment_and_document_source_trust_roundtrip() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "CT").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let issue = make_issue(&store, company.id, "Task", Some(agent.id)).await;
        let trust = json!({
            "preset": "low_trust_review",
            "rawOutputDisposition": "quarantine",
            "sourceIssueId": issue.id.to_string(),
        });
        let stamped = store
            .create_comment(
                company.id,
                issue.id,
                Some(agent.id),
                None,
                None,
                "low trust note",
                Some("req-trust-1"),
                Some(&trust),
            )
            .await
            .expect("stamped comment");
        let plain = store
            .create_comment(
                company.id,
                issue.id,
                None,
                Some("user-1"),
                None,
                "plain note",
                None,
                None,
            )
            .await
            .expect("plain comment");
        let listed = store.list_comments(issue.id).await.expect("list");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["sourceTrust"], trust);
        assert_eq!(listed[1]["sourceTrust"], Value::Null);
        let one = store
            .get_issue_comment(stamped)
            .await
            .expect("get stamped")
            .expect("row");
        assert_eq!(one["sourceTrust"], trust);
        let two = store
            .get_issue_comment(plain)
            .await
            .expect("get plain")
            .expect("row");
        assert_eq!(two["sourceTrust"], Value::Null);

        // Document projection (heartbeat-context read).
        let doc_id = seed_issue_document(&store, company.id, issue.id, "plan").await;
        sqlx::query("UPDATE documents SET source_trust = ? WHERE id = ?")
            .bind(trust.to_string())
            .bind(doc_id.to_string())
            .execute(store.pool())
            .await
            .expect("stamp document row");
        let doc = store
            .get_issue_document_by_key(issue.id, "plan")
            .await
            .expect("get document")
            .expect("row");
        assert_eq!(doc["sourceTrust"], trust);
        let empty = store
            .get_issue_document_by_key(issue.id, "nope")
            .await
            .expect("miss");
        assert!(empty.is_none());
    });
}

#[test]
fn annotation_comment_binds_source_trust() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "AN").await;
        let agent = make_agent(&store, company.id, "Author").await;
        let issue = make_issue(&store, company.id, "Doc issue", Some(agent.id)).await;
        let document_id = seed_issue_document(&store, company.id, issue.id, "plan").await;
        let thread = store
            .create_annotation_thread(&json!({
                "companyId": company.id.to_string(),
                "issueId": issue.id.to_string(),
                "documentId": document_id.to_string(),
                "baseRevisionNumber": 1,
                "anchorSelector": {
                    "quote": { "exact": "hello", "prefix": "pre", "suffix": "post" },
                    "position": { "normalizedStart": 0, "normalizedEnd": 5 },
                },
                "createdByAgentId": agent.id.to_string(),
            }))
            .await
            .expect("thread");
        let thread_id = thread["id"].as_str().expect("thread id");
        let trust = json!({ "preset": "low_trust_review" });
        let stamped = store
            .add_annotation_comment(&json!({
                "companyId": company.id.to_string(),
                "threadId": thread_id,
                "body": "stamped note",
                "authorAgentId": agent.id.to_string(),
                "sourceTrust": trust,
            }))
            .await
            .expect("stamped annotation");
        assert_eq!(stamped["sourceTrust"], trust);
        let plain = store
            .add_annotation_comment(&json!({
                "companyId": company.id.to_string(),
                "threadId": thread_id,
                "body": "plain note",
                "authorAgentId": agent.id.to_string(),
            }))
            .await
            .expect("plain annotation");
        assert_eq!(plain["sourceTrust"], Value::Null);
        let err = store
            .add_annotation_comment(&json!({
                "companyId": company.id.to_string(),
                "threadId": thread_id,
                "body": "bad note",
                "sourceTrust": "forged-string",
            }))
            .await
            .expect_err("non-object stamp refused");
        assert!(matches!(err, StoreError::InvalidData(_, _)), "{err:?}");
    });
}

#[test]
fn case_documents_roundtrip_and_conflicts() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "CD").await;
        let agent = make_agent(&store, company.id, "Clerk").await;
        let case_id = make_case(&store, company.id, agent.id).await;

        // Create: title defaults to the key, revision 1.
        let created = store
            .put_case_document(
                company.id,
                case_id,
                "notes",
                None,
                "markdown",
                "first body",
                Some("initial"),
                None,
                "agent",
                None,
                Some(agent.id),
                None,
            )
            .await
            .expect("create doc");
        assert_eq!(created["document"]["title"], "notes");
        assert_eq!(created["document"]["latestBody"], "first body");
        assert!(created["document"].get("body").is_none());
        assert!(created["document"].get("key").is_none());
        assert_eq!(created["revision"]["revisionNumber"], 1);
        assert_eq!(created["revision"]["changeSummary"], "initial");
        let rev1 =
            Uuid::parse_str(created["revision"]["id"].as_str().expect("rev id")).expect("uuid");

        // Flat GET carries key + body + latestBody.
        let flat = store
            .get_case_document(company.id, case_id, "notes")
            .await
            .expect("get")
            .expect("row");
        assert_eq!(flat["key"], "notes");
        assert_eq!(flat["body"], "first body");
        assert_eq!(flat["latestBody"], "first body");
        assert_eq!(flat["latestRevisionNumber"], 1);

        // Missing base on existing -> Conflict; mismatched -> Conflict.
        let err = store
            .put_case_document(
                company.id,
                case_id,
                "notes",
                None,
                "markdown",
                "second body",
                None,
                None,
                "user",
                Some("user-1"),
                None,
                None,
            )
            .await
            .expect_err("missing base");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
        let err = store
            .put_case_document(
                company.id,
                case_id,
                "notes",
                None,
                "markdown",
                "second body",
                None,
                Some(Uuid::now_v7()),
                "user",
                Some("user-1"),
                None,
                None,
            )
            .await
            .expect_err("mismatched base");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");

        // Correct base updates; title absent keeps existing title.
        let updated = store
            .put_case_document(
                company.id,
                case_id,
                "notes",
                None,
                "markdown",
                "second body",
                Some("edit"),
                Some(rev1),
                "user",
                Some("user-1"),
                None,
                None,
            )
            .await
            .expect("update doc");
        assert_eq!(updated["document"]["title"], "notes");
        assert_eq!(updated["revision"]["revisionNumber"], 2);
        let rev2 =
            Uuid::parse_str(updated["revision"]["id"].as_str().expect("rev2 id")).expect("uuid");

        // Lock: PUT conflicts; lock/unlock are idempotent.
        let locked = store
            .set_case_document_lock(
                company.id,
                case_id,
                "notes",
                true,
                None,
                Some("user-1"),
                None,
            )
            .await
            .expect("lock");
        assert!(locked["lockedAt"].is_string());
        let locked_again = store
            .set_case_document_lock(
                company.id,
                case_id,
                "notes",
                true,
                None,
                Some("user-1"),
                None,
            )
            .await
            .expect("lock again idempotent");
        assert_eq!(locked_again["lockedAt"], locked["lockedAt"]);
        let err = store
            .put_case_document(
                company.id,
                case_id,
                "notes",
                Some("T"),
                "markdown",
                "third",
                None,
                Some(rev2),
                "user",
                Some("user-1"),
                None,
                None,
            )
            .await
            .expect_err("locked put");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
        let err = store
            .restore_case_document(
                company.id,
                case_id,
                "notes",
                rev1,
                "user",
                Some("user-1"),
                None,
                None,
            )
            .await
            .expect_err("locked restore");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
        let err = store
            .delete_case_document(company.id, case_id, "notes", None)
            .await
            .expect_err("locked delete");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
        let unlocked = store
            .set_case_document_lock(
                company.id,
                case_id,
                "notes",
                false,
                None,
                Some("user-1"),
                None,
            )
            .await
            .expect("unlock");
        assert!(unlocked["lockedAt"].is_null());
        store
            .set_case_document_lock(
                company.id,
                case_id,
                "notes",
                false,
                None,
                Some("user-1"),
                None,
            )
            .await
            .expect("unlock again idempotent");

        // Restore rev1 -> new revision 3 with upstream summary.
        let restored = store
            .restore_case_document(
                company.id,
                case_id,
                "notes",
                rev1,
                "user",
                Some("user-1"),
                None,
                None,
            )
            .await
            .expect("restore");
        assert_eq!(restored["document"]["body"], "first body");
        assert_eq!(restored["document"]["key"], "notes");
        assert_eq!(restored["revision"]["revisionNumber"], 3);
        assert_eq!(
            restored["revision"]["changeSummary"],
            "Restored from revision 1"
        );
        assert_eq!(restored["restoredFromRevisionId"], rev1.to_string());
        assert_eq!(restored["restoredFromRevisionNumber"], 1);
        let rev3 =
            Uuid::parse_str(restored["revision"]["id"].as_str().expect("rev3 id")).expect("uuid");
        let err = store
            .restore_case_document(
                company.id,
                case_id,
                "notes",
                rev3,
                "user",
                Some("user-1"),
                None,
                None,
            )
            .await
            .expect_err("already latest");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
        let err = store
            .restore_case_document(
                company.id,
                case_id,
                "notes",
                Uuid::now_v7(),
                "user",
                Some("user-1"),
                None,
                None,
            )
            .await
            .expect_err("missing revision");
        assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");

        // Revisions envelope DESC with honest enrichment nulls.
        let envelope = store
            .list_case_document_revisions(company.id, case_id, "notes")
            .await
            .expect("revisions")
            .expect("row");
        assert_eq!(envelope["key"], "notes");
        assert_eq!(envelope["document"]["latestRevisionNumber"], 3);
        let numbers: Vec<i64> = envelope["revisions"]
            .as_array()
            .expect("revisions array")
            .iter()
            .map(|r| r["revisionNumber"].as_i64().expect("number"))
            .collect();
        assert_eq!(numbers, vec![3, 2, 1]);
        assert!(envelope["revisions"][0]["actorAgentName"].is_null());
        assert!(envelope["revisions"][0]["issue"].is_null());
        assert!(envelope["revisions"][0]["documentId"].is_string());

        // Detail embed shape + include_bodies switch.
        let with_bodies = store
            .list_case_documents(company.id, case_id, true)
            .await
            .expect("list with bodies");
        assert_eq!(with_bodies.len(), 1);
        assert_eq!(with_bodies[0]["key"], "notes");
        assert_eq!(with_bodies[0]["document"]["latestBody"], "first body");
        let without = store
            .list_case_documents(company.id, case_id, false)
            .await
            .expect("list without bodies");
        assert!(without[0]["document"].get("latestBody").is_none());
        assert!(without[0]["document"].get("body").is_none());

        // document_revised events: create + update + restore.
        let events = store.list_case_events(case_id, 50).await.expect("events");
        let revised = events
            .iter()
            .filter(|e| e["kind"] == "document_revised")
            .count();
        assert_eq!(revised, 3);

        // Missing doc: delete false, supplied base conflicts.
        assert!(
            !store
                .delete_case_document(company.id, case_id, "absent", None)
                .await
                .expect("delete missing")
        );
        let err = store
            .put_case_document(
                company.id,
                case_id,
                "fresh",
                None,
                "markdown",
                "body",
                None,
                Some(Uuid::now_v7()),
                "user",
                Some("user-1"),
                None,
                None,
            )
            .await
            .expect_err("missing with base");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
        // Lock of missing doc -> NotFound.
        let err = store
            .set_case_document_lock(company.id, case_id, "absent", true, None, None, None)
            .await
            .expect_err("lock missing");
        assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");
        // Cross-company reads never surface the document.
        let other = make_company(&store, "CE").await;
        let err = store
            .get_case_document(other.id, case_id, "notes")
            .await
            .expect_err("cross-company get");
        assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");

        // Delete existing -> true, then gone.
        assert!(
            store
                .delete_case_document(company.id, case_id, "notes", None)
                .await
                .expect("delete")
        );
        assert!(
            store
                .get_case_document(company.id, case_id, "notes")
                .await
                .expect("get after delete")
                .is_none()
        );
    });
}

#[test]
fn labels_crud_patch_set_and_filter() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "LB").await;
        let agent = make_agent(&store, company.id, "Clerk").await;
        let case_id = make_case(&store, company.id, agent.id).await;
        let alpha = store
            .create_label(company.id, "alpha", "#111111")
            .await
            .expect("alpha");
        let beta = store
            .create_label(company.id, "beta", "#222222")
            .await
            .expect("beta");
        let alpha_id = Uuid::parse_str(alpha["id"].as_str().expect("id")).expect("uuid");
        let beta_id = Uuid::parse_str(beta["id"].as_str().expect("id")).expect("uuid");
        // Duplicate name in company -> Conflict.
        let err = store
            .create_label(company.id, "alpha", "#333333")
            .await
            .expect_err("dup label");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
        // List ordered by name ASC.
        let labels = store.list_labels(company.id).await.expect("list labels");
        let names: Vec<&str> = labels.iter().filter_map(|l| l["name"].as_str()).collect();
        assert_eq!(names, vec!["alpha", "beta"]);

        // PATCH label set (labelIds) + events; order name ASC.
        store
            .patch_case(
                company.id,
                case_id,
                &json!({ "labelIds": [beta_id, alpha_id], "actorType": "user", "actorUserId": "user-1" }),
            )
            .await
            .expect("patch labels");
        let attached = store
            .list_case_labels(company.id, case_id)
            .await
            .expect("case labels");
        let attached_names: Vec<&str> =
            attached.iter().filter_map(|l| l["name"].as_str()).collect();
        assert_eq!(attached_names, vec!["alpha", "beta"]);
        let events = store.list_case_events(case_id, 50).await.expect("events");
        assert_eq!(
            events.iter().filter(|e| e["kind"] == "label_added").count(),
            2
        );

        // Foreign label rolls the WHOLE patch back (title too).
        let other = make_company(&store, "LC").await;
        let foreign = store
            .create_label(other.id, "foreign", "#000000")
            .await
            .expect("foreign label");
        let foreign_id = Uuid::parse_str(foreign["id"].as_str().expect("id")).expect("uuid");
        let title_before = store
            .get_case_by_ref(company.id, &case_id.to_string())
            .await
            .expect("case")
            .expect("row")["title"]
            .clone();
        let err = store
            .patch_case(
                company.id,
                case_id,
                &json!({ "title": "Should not stick", "labelIds": [foreign_id] }),
            )
            .await
            .expect_err("foreign label patch");
        assert!(matches!(err, StoreError::InvalidData(_, _)), "{err:?}");
        let after = store
            .get_case_by_ref(company.id, &case_id.to_string())
            .await
            .expect("case after")
            .expect("row");
        assert_eq!(after["title"], title_before);
        assert_eq!(
            store
                .list_case_labels(company.id, case_id)
                .await
                .expect("labels after rollback")
                .len(),
            2
        );

        // labelIds wins over labels when both present.
        store
            .patch_case(
                company.id,
                case_id,
                &json!({ "labels": [alpha_id], "labelIds": [beta_id] }),
            )
            .await
            .expect("patch precedence");
        let attached = store
            .list_case_labels(company.id, case_id)
            .await
            .expect("case labels precedence");
        assert_eq!(attached.len(), 1);
        assert_eq!(attached[0]["id"], beta_id.to_string());

        // List filter: labelId, label alias, and precedence.
        let by_id = store
            .list_cases(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &json!({ "labelId": beta_id }),
                10,
                0,
            )
            .await
            .expect("filter labelId");
        assert_eq!(by_id.len(), 1);
        let by_label = store
            .list_cases(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &json!({ "label": beta_id }),
                10,
                0,
            )
            .await
            .expect("filter label");
        assert_eq!(by_label.len(), 1);
        let precedence = store
            .list_cases(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &json!({ "labelId": beta_id, "label": alpha_id }),
                10,
                0,
            )
            .await
            .expect("filter precedence");
        assert_eq!(precedence.len(), 1);
        assert!(
            store
                .list_cases(
                    company.id,
                    &paperclip_db::resource_visibility::ReadScope::System,
                    &json!({ "labelId": alpha_id }),
                    10,
                    0
                )
                .await
                .expect("filter alpha")
                .is_empty()
        );

        // Empty array clears with removal events.
        store
            .patch_case(company.id, case_id, &json!({ "labelIds": [] }))
            .await
            .expect("clear labels");
        assert!(
            store
                .list_case_labels(company.id, case_id)
                .await
                .expect("cleared")
                .is_empty()
        );
        let events = store.list_case_events(case_id, 50).await.expect("events 2");
        assert!(
            events
                .iter()
                .filter(|e| e["kind"] == "label_removed")
                .count()
                >= 2,
            "{events:?}"
        );

        // Delete: cross-company -> None; own -> removed row.
        assert!(
            store
                .delete_label(other.id, beta_id)
                .await
                .expect("cross delete")
                .is_none()
        );
        let removed = store
            .delete_label(company.id, beta_id)
            .await
            .expect("delete")
            .expect("removed row");
        assert_eq!(removed["name"], "beta");
        let remaining = store.list_labels(company.id).await.expect("labels left");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0]["name"], "alpha");
    });
}

async fn make_decision(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    issue_id: Uuid,
    run_id: Uuid,
    continuation_policy: &str,
    targets: &[Uuid],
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
            &json!([
                { "id": "approve", "label": "Approve", "effects": [] },
            ]),
            None,
            "2999-01-01T00:00:00Z",
            None,
            "decision-spec-v1.deadbeef",
            &json!({}),
            continuation_policy,
            &json!({ "source": "test" }),
            targets,
        )
        .await
        .expect("create decision");
    Uuid::parse_str(decision["id"].as_str().expect("id")).expect("uuid")
}

#[test]
fn decision_effects_execute_replay_defer_and_settle() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "DE").await;
        let agent = make_agent(&store, company.id, "Decider").await;
        let origin = make_issue(&store, company.id, "Origin", Some(agent.id)).await;
        let target = make_issue(&store, company.id, "Target", Some(agent.id)).await;
        let run_id = seed_run(&store, company.id, agent.id, Some(origin.id)).await;
        let decision_id = make_decision(
            &store,
            company.id,
            agent.id,
            origin.id,
            run_id,
            "none",
            &[target.id],
        )
        .await;
        let decided = store
            .claim_decision_decide(
                decision_id,
                "approve",
                &json!({}),
                "user-1",
                Some("decide-1"),
                false,
                None,
                &json!({ "source": "test" }),
            )
            .await
            .expect("claim decide");
        assert_eq!(decided["executionStatus"], "running");

        let details = json!({ "originResponsibleUserId": "user-9" });
        // Seconds-form expectation vs millisecond stored form:
        // the strict compare normalizes both sides (S3.1 PIN).
        let stored_updated: String =
            sqlx::query_scalar("SELECT updated_at FROM issues WHERE id = ?")
                .bind(target.id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("target updated_at");
        let target_updated = format!("{}Z", &stored_updated[..stored_updated.len() - 5]);
        // idx0: comment executes (strict with normalized-equal ts).
        let executed = store
            .execute_decision_comment_effect(
                decision_id,
                0,
                company.id,
                target.id,
                "effect note",
                "user-1",
                run_id,
                "decision-effect:idx0",
                Some(&target_updated),
                &details,
            )
            .await
            .expect("comment effect");
        assert_eq!(executed["status"], "executed");
        assert_eq!(executed["effectIndex"], 0);
        let comment_id = executed["result"]["commentId"]
            .as_str()
            .expect("comment id");
        let comments = store.list_comments(target.id).await.expect("comments");
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0]["id"], comment_id);
        assert_eq!(comments[0]["authorUserId"], "user-1");
        let run_of_comment: Option<String> =
            sqlx::query_scalar("SELECT created_by_run_id FROM issue_comments WHERE id = ?")
                .bind(comment_id)
                .fetch_one(store.pool())
                .await
                .expect("comment run");
        assert_eq!(run_of_comment.as_deref(), Some(run_id.to_string().as_str()));

        // Replay: same terminal row, no duplicate comment.
        let replay = store
            .execute_decision_comment_effect(
                decision_id,
                0,
                company.id,
                target.id,
                "effect note",
                "user-1",
                run_id,
                "decision-effect:idx0",
                Some(&target_updated),
                &details,
            )
            .await
            .expect("replay");
        assert_eq!(replay["id"], executed["id"]);
        assert_eq!(
            store
                .list_comments(target.id)
                .await
                .expect("comments 2")
                .len(),
            1
        );

        // idx1: strict-stale -> skipped/target_changed.
        let skipped = store
            .execute_decision_comment_effect(
                decision_id,
                1,
                company.id,
                target.id,
                "stale note",
                "user-1",
                run_id,
                "decision-effect:idx1",
                Some("2020-01-01T00:00:00.000Z"),
                &details,
            )
            .await
            .expect("stale effect");
        assert_eq!(skipped["status"], "skipped");
        assert_eq!(skipped["error"], "target_changed");

        // idx2: deleted target -> failed/invalid_effect_reference.
        let missing = store
            .execute_decision_comment_effect(
                decision_id,
                2,
                company.id,
                Uuid::now_v7(),
                "ghost",
                "user-1",
                run_id,
                "decision-effect:idx2",
                None,
                &details,
            )
            .await
            .expect("missing target effect");
        assert_eq!(missing["status"], "failed");
        assert_eq!(missing["error"], "invalid_effect_reference");

        // idx3: cross-company target -> failed/invalid_effect_reference.
        let other_company = make_company(&store, "DF").await;
        let foreign_agent = make_agent(&store, other_company.id, "Foreign").await;
        let foreign_issue =
            make_issue(&store, other_company.id, "Foreign", Some(foreign_agent.id)).await;
        let cross = store
            .execute_decision_comment_effect(
                decision_id,
                3,
                company.id,
                foreign_issue.id,
                "cross",
                "user-1",
                run_id,
                "decision-effect:idx3",
                None,
                &details,
            )
            .await
            .expect("cross effect");
        assert_eq!(cross["status"], "failed");
        assert_eq!(cross["error"], "invalid_effect_reference");

        // idx4: deferred effect type records a loud failed row.
        let deferred = store
            .record_deferred_decision_effect(decision_id, 4, "assign_issue", target.id, &details)
            .await
            .expect("deferred effect");
        assert_eq!(deferred["status"], "failed");
        assert_eq!(deferred["error"], "deferred_effect_type");
        assert_eq!(deferred["result"]["reason"], "deferred_effect_type");
        assert_eq!(deferred["result"]["effectType"], "assign_issue");
        let deferred_replay = store
            .record_deferred_decision_effect(decision_id, 4, "assign_issue", target.id, &details)
            .await
            .expect("deferred replay");
        assert_eq!(deferred_replay["id"], deferred["id"]);

        // idx5: status effect stamps done + optional comment.
        let status_issue = make_issue(&store, company.id, "StatusTarget", Some(agent.id)).await;
        let status_row = store
            .execute_decision_status_effect(
                decision_id,
                5,
                company.id,
                status_issue.id,
                "done",
                Some("closing note"),
                "user-1",
                run_id,
                "decision-effect:idx5",
                None,
                &details,
            )
            .await
            .expect("status effect");
        assert_eq!(status_row["status"], "executed");
        assert_eq!(status_row["result"]["status"], "done");
        assert_eq!(status_row["result"]["issueId"], status_issue.id.to_string());
        let after = store
            .get_issue(status_issue.id)
            .await
            .expect("status issue");
        assert_eq!(after.status, IssueStatus::Done);
        assert!(after.completed_at.is_some());
        assert_eq!(
            store
                .list_comments(status_issue.id)
                .await
                .expect("status comments")
                .len(),
            1
        );

        // idx6: lenient (no expected ts) executes regardless.
        let lenient = store
            .execute_decision_comment_effect(
                decision_id,
                6,
                company.id,
                target.id,
                "lenient note",
                "user-1",
                run_id,
                "decision-effect:idx6",
                None,
                &details,
            )
            .await
            .expect("lenient effect");
        assert_eq!(lenient["status"], "executed");

        // Ordered executions list.
        let executions = store
            .list_decision_effect_executions(decision_id)
            .await
            .expect("executions");
        let indexes: Vec<i64> = executions
            .iter()
            .map(|e| e["effectIndex"].as_i64().expect("index"))
            .collect();
        assert_eq!(indexes, vec![0, 1, 2, 3, 4, 5, 6]);

        // Settle: CAS running -> partial, metadata merges.
        let settled = store
            .settle_decision_execution(decision_id, "partial", &json!({ "settleMarker": 1 }))
            .await
            .expect("settle");
        assert_eq!(settled["executionStatus"], "partial");
        assert_eq!(settled["metadata"]["settleMarker"], 1);
        assert_eq!(settled["metadata"]["decideIdempotencyKey"], "decide-1");
        let err = store
            .settle_decision_execution(decision_id, "succeeded", &json!({}))
            .await
            .expect_err("second settle");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
        let err = store
            .settle_decision_execution(decision_id, "bogus", &json!({}))
            .await
            .expect_err("bad settle status");
        assert!(matches!(err, StoreError::InvalidData(_, _)), "{err:?}");
    });
}

#[test]
fn decision_continuation_pending_and_delivered() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "DC").await;
        let agent = make_agent(&store, company.id, "Decider").await;
        let issue = make_issue(&store, company.id, "Origin", Some(agent.id)).await;
        let run_id = seed_run(&store, company.id, agent.id, Some(issue.id)).await;
        let decision_id = make_decision(
            &store,
            company.id,
            agent.id,
            issue.id,
            run_id,
            "wake_origin_agent",
            &[issue.id],
        )
        .await;
        let decided = store
            .claim_decision_decide(
                decision_id,
                "approve",
                &json!({}),
                "user-1",
                None,
                false,
                None,
                &json!({ "source": "test" }),
            )
            .await
            .expect("decide");
        assert_eq!(decided["metadata"]["continuationPending"], true);
        assert!(
            store
                .mark_decision_continuation_delivered(decision_id, "2026-06-01T00:00:00Z")
                .await
                .expect("deliver")
        );
        let after = store.get_decision(decision_id).await.expect("decision");
        assert_eq!(after["metadata"]["continuationPending"], false);
        assert_eq!(
            after["metadata"]["continuationDeliveredAt"],
            "2026-06-01T00:00:00.000Z"
        );
        assert!(
            !store
                .mark_decision_continuation_delivered(decision_id, "2026-06-02T00:00:00Z")
                .await
                .expect("deliver again")
        );

        // Dismiss on a wake-policy decision: succeeded + pending.
        let second_id = make_decision(
            &store,
            company.id,
            agent.id,
            issue.id,
            run_id,
            "wake_origin_agent",
            &[issue.id],
        )
        .await;
        let dismissed = store
            .claim_decision_dismiss(second_id, "user-1", Some("no"), &json!({}))
            .await
            .expect("dismiss");
        assert_eq!(dismissed["executionStatus"], "succeeded");
        assert_eq!(dismissed["metadata"]["continuationPending"], true);
    });
}

#[test]
fn import_agents_atomic_roundtrip_collisions_and_rollback() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "IM").await;
        let inputs = vec![
            json!({
                "slug": "boss",
                "name": "Boss",
                "role": "ceo",
                "title": "Chief",
                "capabilities": "leadership body",
                "adapter_type": "process",
                "adapter_config": {},
                "env_bindings": {
                    "MODE": { "kind": "plain", "value": "safe" },
                    "TOKEN": { "kind": "secret", "secret_key": "tok" },
                },
            }),
            json!({
                "slug": "worker",
                "name": "Worker",
                "role": "engineer",
                "adapter_type": "process",
                "adapter_config": {},
                "reports_to_slug": "boss",
                "pending_approval": true,
                "env_bindings": {
                    "TOKEN": { "kind": "secret", "secret_key": "tok" },
                },
            }),
        ];
        let mut ciphertexts = BTreeMap::new();
        ciphertexts.insert("tok".to_owned(), "cipher-text-1".to_owned());
        let created = store
            .import_agents_atomic(company.id, &inputs, &ciphertexts)
            .await
            .expect("import");
        assert_eq!(created.len(), 2);
        assert_eq!(created[0]["action"], "created");
        assert_eq!(created[1]["action"], "created");
        let boss_id = Uuid::parse_str(created[0]["id"].as_str().expect("boss id")).expect("uuid");
        let worker_id =
            Uuid::parse_str(created[1]["id"].as_str().expect("worker id")).expect("uuid");

        // Plain env lands in adapter_config; secret_ref resolves
        // to a secret row holding only the ciphertext.
        let boss = store.get_agent(boss_id).await.expect("boss");
        assert_eq!(boss.capabilities.as_deref(), Some("leadership body"));
        assert_eq!(boss.adapter_config["env"]["MODE"]["value"], "safe");
        assert_eq!(boss.adapter_config["env"]["TOKEN"]["type"], "secret_ref");
        let secret_id_text = boss.adapter_config["env"]["TOKEN"]["secretId"]
            .as_str()
            .expect("secret id")
            .to_owned();
        let secret_row: (String, String) =
            sqlx::query_as("SELECT name, ciphertext FROM company_secrets WHERE id = ?")
                .bind(&secret_id_text)
                .fetch_one(store.pool())
                .await
                .expect("secret row");
        assert_eq!(secret_row.1, "cipher-text-1");

        // Binding sync rows target each agent (target_type agent).
        let binding_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM company_secret_bindings \
             WHERE company_id = ? AND target_type = 'agent' AND config_path = 'env.TOKEN'",
        )
        .bind(company.id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("binding count");
        assert_eq!(binding_count, 2);

        // reportsTo second pass + pending approval status.
        let worker = store.get_agent(worker_id).await.expect("worker");
        assert_eq!(worker.reports_to, Some(boss_id));
        assert_eq!(
            worker.status.as_str(),
            paperclip_domain::AgentStatus::PendingApproval.as_str()
        );

        // Rename collisions on re-apply (default strategy).
        let renamed = store
            .import_agents_atomic(company.id, &inputs, &ciphertexts)
            .await
            .expect("re-import rename");
        assert_eq!(renamed[0]["name"], "Boss (2)");
        assert_eq!(renamed[0]["action"], "created");

        // Skip collisions: existing agents returned untouched.
        let mut skip_inputs = inputs.clone();
        skip_inputs[0]["collision_strategy"] = json!("skip");
        skip_inputs[1]["collision_strategy"] = json!("skip");
        let secret_count_before: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM company_secrets WHERE company_id = ?")
                .bind(company.id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("secret count before");
        let skipped = store
            .import_agents_atomic(company.id, &skip_inputs, &ciphertexts)
            .await
            .expect("import skip");
        assert!(skipped.iter().all(|row| row["action"] == "skipped"));
        let secret_count_after: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM company_secrets WHERE company_id = ?")
                .bind(company.id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("secret count after");
        assert_eq!(secret_count_after, secret_count_before);

        // Forced mid-tx failure (second agent secret slot has no
        // ciphertext): zero agents and zero secrets survive.
        let fresh = make_company(&store, "IN").await;
        let bad_inputs = vec![
            json!({
                "slug": "first", "name": "First", "role": "engineer",
                "adapter_type": "process", "adapter_config": {},
            }),
            json!({
                "slug": "second", "name": "Second", "role": "engineer",
                "adapter_type": "process", "adapter_config": {},
                "env_bindings": {
                    "TOKEN": { "kind": "secret", "secret_key": "missing-slot" },
                },
            }),
        ];
        let err = store
            .import_agents_atomic(fresh.id, &bad_inputs, &ciphertexts)
            .await
            .expect_err("mid-tx failure");
        assert!(matches!(err, StoreError::InvalidData(_, _)), "{err:?}");
        assert!(
            store
                .list_agents(fresh.id)
                .await
                .expect("fresh agents")
                .is_empty()
        );
        let orphan_secrets: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM company_secrets WHERE company_id = ?")
                .bind(fresh.id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("orphan secrets");
        assert_eq!(orphan_secrets, 0);

        // Unknown role aborts before any write.
        let bad_role = vec![json!({
            "slug": "x", "name": "X", "role": "wizard",
            "adapter_type": "process", "adapter_config": {},
        })];
        let err = store
            .import_agents_atomic(fresh.id, &bad_role, &ciphertexts)
            .await
            .expect_err("unknown role");
        assert!(matches!(err, StoreError::InvalidData(_, _)), "{err:?}");
        assert!(
            store
                .list_agents(fresh.id)
                .await
                .expect("fresh agents 2")
                .is_empty()
        );
    });
}

#[test]
fn skill_policy_occ_replace_and_reset() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "SP").await;
        // No row = honest open default at revision 0.
        let initial = store
            .get_skill_policy(company.id)
            .await
            .expect("default policy");
        assert_eq!(initial["revision"], 0);
        assert_eq!(initial["defaultEffect"], "allow");
        assert_eq!(initial["rules"], json!([]));
        assert_eq!(initial["materialized"], false);

        // Stale expected revision conflicts.
        let err = store
            .replace_skill_policy(
                company.id,
                5,
                &json!({ "defaultEffect": "deny", "rules": [] }),
            )
            .await
            .expect_err("stale occ");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");

        // Bad default effect is InvalidData, no row written.
        let err = store
            .replace_skill_policy(company.id, 0, &json!({ "defaultEffect": "maybe" }))
            .await
            .expect_err("bad effect");
        assert!(matches!(err, StoreError::InvalidData(_, _)), "{err:?}");

        // Insert-if-absent at expected 0, then OCC increment.
        let first = store
            .replace_skill_policy(
                company.id,
                0,
                &json!({
                    "schemaVersion": 1,
                    "defaultEffect": "deny",
                    "rules": [{ "id": "r1", "effect": "allow" }],
                }),
            )
            .await
            .expect("first replace");
        assert_eq!(first["revision"], 1);
        assert_eq!(first["defaultEffect"], "deny");
        assert_eq!(first["materialized"], true);
        let err = store
            .replace_skill_policy(company.id, 0, &json!({ "defaultEffect": "allow" }))
            .await
            .expect_err("stale after insert");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
        let second = store
            .replace_skill_policy(
                company.id,
                1,
                &json!({ "defaultEffect": "allow", "rules": [] }),
            )
            .await
            .expect("second replace");
        assert_eq!(second["revision"], 2);
        assert_eq!(second["defaultEffect"], "allow");

        // Reset returns to the open default; second reset false.
        assert!(store.reset_skill_policy(company.id).await.expect("reset"));
        let after = store
            .get_skill_policy(company.id)
            .await
            .expect("policy after reset");
        assert_eq!(after["revision"], 0);
        assert_eq!(after["materialized"], false);
        assert!(
            !store
                .reset_skill_policy(company.id)
                .await
                .expect("reset again")
        );

        // Other companies are independent.
        let other = make_company(&store, "SQ").await;
        let other_policy = store
            .get_skill_policy(other.id)
            .await
            .expect("other policy");
        assert_eq!(other_policy["revision"], 0);
        assert_eq!(other_policy["materialized"], false);
    });
}
