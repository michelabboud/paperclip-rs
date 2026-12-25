//! Phase 10 DB-half store tests (contract
//! `docs/plans/2026-12-09-phase10-contract.md` S1-S10).
//!
//! In-memory SQLite only (`Store::connect_memory`), created by
//! each test itself. Route-level gates (flags, actor authz) are
//! server-lane tests; these pin store semantics: idempotency,
//! owner invariants, claim-once transitions, dedup arbiters,
//! counters and pointers.

use std::future::Future;

use paperclip_db::responsibility_versions::NewArea;
use paperclip_db::{NewIssue, Store, StoreError};
use paperclip_domain::{AdapterType, Agent, AgentRole, Company, Issue, IssuePriority};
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

fn finance_input(amount: &str, key: &str) -> Value {
    json!({
        "idempotencyKey": key,
        "eventKind": "inference_charge",
        "direction": "debit",
        "biller": "acme",
        "amountCents": amount,
        "occurredAt": "2026-01-15T10:00:00Z",
    })
}

const RANGE_FROM: &str = "2026-01-01T00:00:00Z";
const RANGE_TO: &str = "2026-12-31T00:00:00Z";

#[test]
fn finance_record_idempotent_replay_and_conflict() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "FN").await;
        let input = finance_input("12.5000000", "k-1");
        let first = store
            .record_finance_event(company.id, &input)
            .await
            .expect("record");
        assert_eq!(first["amountCentsExact"], "12.5000000");
        assert_eq!(first["amountSubCents"], 125_000_000);
        assert_eq!(first["currency"], "USD");
        let replay = store
            .record_finance_event(company.id, &input)
            .await
            .expect("replay");
        assert_eq!(replay["id"], first["id"]);
        // Same key, different amount -> Conflict (hash differs).
        let clash = finance_input("13.0000000", "k-1");
        let err = store
            .record_finance_event(company.id, &clash)
            .await
            .expect_err("clash must fail");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
        // Number input rounds half away from zero at 7 places.
        let rounded = store
            .record_finance_event(
                company.id,
                &json!({
                    "eventKind": "platform_fee",
                    "biller": "acme",
                    "amountCents": "1.00000005",
                    "occurredAt": "2026-01-15T10:00:00Z",
                }),
            )
            .await
            .expect("rounded record");
        assert_eq!(rounded["amountCentsExact"], "1.0000001");
        assert_eq!(rounded["amountSubCents"], 10_000_001);
        let list = store
            .list_finance_events(company.id, RANGE_FROM, RANGE_TO, 10)
            .await
            .expect("list");
        assert_eq!(list.as_array().expect("array").len(), 2);
    });
}

#[test]
fn finance_validation_and_belongs_checks() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "FV").await;
        let other = make_company(&store, "FW").await;
        let other_agent = make_agent(&store, other.id, "Outsider").await;
        let base = |patch: Value| {
            let mut input = finance_input("1.0000000", "v-1");
            input
                .as_object_mut()
                .expect("object")
                .extend(patch.as_object().expect("patch").clone());
            input
        };
        // Negative money.
        let err = store
            .record_finance_event(company.id, &base(json!({ "amountCents": "-1" })))
            .await
            .expect_err("negative");
        assert!(matches!(err, StoreError::InvalidData(_, _)), "{err:?}");
        // Above i64::MAX sub-cents.
        let err = store
            .record_finance_event(
                company.id,
                &base(json!({ "amountCents": "9999999999999999999" })),
            )
            .await
            .expect_err("overflow");
        assert!(matches!(err, StoreError::InvalidData(_, _)), "{err:?}");
        // Unknown kind / unit / adapter.
        for patch in [
            json!({ "eventKind": "nope" }),
            json!({ "unit": "parsecs" }),
            json!({ "executionAdapterType": "nope_local" }),
        ] {
            let err = store
                .record_finance_event(company.id, &base(patch))
                .await
                .expect_err("bad enum");
            assert!(matches!(err, StoreError::InvalidData(_, _)), "{err:?}");
        }
        // Client-set provider_cost_report source is server-forced.
        let err = store
            .record_finance_event(
                company.id,
                &base(json!({ "metadataJson": { "source": "provider_cost_report" } })),
            )
            .await
            .expect_err("provider source");
        assert!(matches!(err, StoreError::InvalidData(_, _)), "{err:?}");
        // Cross-company agent reference -> NotFound (contract pin).
        let err = store
            .record_finance_event(company.id, &base(json!({ "agentId": other_agent.id })))
            .await
            .expect_err("cross-company agent");
        assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");
        // Missing occurredAt.
        let mut no_occ = base(json!({}));
        no_occ.as_object_mut().expect("object").remove("occurredAt");
        let err = store
            .record_finance_event(company.id, &no_occ)
            .await
            .expect_err("occurredAt");
        assert!(matches!(err, StoreError::InvalidData(_, _)), "{err:?}");
    });
}

#[test]
fn finance_summary_buckets_provider_rows() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "FS").await;
        store
            .record_finance_event(company.id, &finance_input("10.0000000", "s-1"))
            .await
            .expect("debit");
        let mut credit = finance_input("4.0000000", "s-2");
        credit["direction"] = json!("credit");
        credit["currency"] = json!("eur");
        store
            .record_finance_event(company.id, &credit)
            .await
            .expect("credit");
        // Provider-reported row: server-forced source, seeded raw
        // (the POST surface rejects client-set source).
        sqlx::query(
            "INSERT INTO finance_events (id, company_id, event_kind, direction, biller, \
             amount_sub_cents, currency, estimated, metadata_json, occurred_at, created_at) \
             VALUES (?, ?, 'inference_charge', 'debit', 'acme', 25000000, 'USD', 0, \
             '{\"source\":\"provider_cost_report\"}', '2026-01-16T10:00:00.000Z', \
             '2026-01-16T10:00:00.000Z')",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(company.id.to_string())
        .execute(store.pool())
        .await
        .expect("seed provider row");
        let summary = store
            .finance_summary(company.id, RANGE_FROM, RANGE_TO)
            .await
            .expect("summary");
        assert_eq!(summary["debitCentsExact"], "10.0000000");
        assert_eq!(summary["providerReportedCentsExact"], "2.5000000");
        assert_eq!(summary["netCentsExact"], "10.0000000");
        let currencies = summary["currencies"].as_array().expect("currencies");
        assert_eq!(currencies.len(), 2);
        let eur = currencies
            .iter()
            .find(|c| c["currency"] == "EUR")
            .expect("eur row");
        assert_eq!(eur["creditCentsExact"], "4.0000000");
        assert_eq!(eur["netCentsExact"], "-4.0000000");
        let by_biller = store
            .finance_by_biller(company.id, RANGE_FROM, RANGE_TO)
            .await
            .expect("by biller");
        let rows = by_biller.as_array().expect("array");
        assert_eq!(rows.len(), 2);
        // Provider row excluded from by-biller debit total.
        let usd: i64 = rows
            .iter()
            .filter(|r| r["currency"] == "USD")
            .map(|r| {
                r["debitCentsExact"]
                    .as_str()
                    .expect("exact")
                    .parse::<f64>()
                    .expect("f64") as i64
            })
            .sum();
        assert_eq!(usd, 10);
        let by_kind = store
            .finance_by_kind(company.id, RANGE_FROM, RANGE_TO)
            .await
            .expect("by kind");
        assert_eq!(by_kind.as_array().expect("array").len(), 2);
    });
}
#[test]
fn trust_policy_roundtrip_and_snapshot_stamp() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "TR").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let project = store
            .create_project(company.id, None, "Proj", None)
            .await
            .expect("project");
        let issue = make_issue(&store, company.id, "Task", Some(agent.id)).await;
        assert_eq!(
            store
                .get_project_execution_policy(project.id)
                .await
                .expect("get none"),
            None
        );
        let policy = json!({ "mode": "worktree", "nested": { "a": 1 } });
        let stored = store
            .set_project_execution_policy(company.id, project.id, &policy)
            .await
            .expect("set project policy");
        assert_eq!(stored, policy);
        assert_eq!(
            store
                .get_project_execution_policy(project.id)
                .await
                .expect("get project policy"),
            Some(policy.clone())
        );
        store
            .set_issue_execution_policy(company.id, issue.id, &policy)
            .await
            .expect("set issue policy");
        assert_eq!(
            store
                .get_issue_execution_policy(issue.id)
                .await
                .expect("get issue policy"),
            Some(policy)
        );
        // Cross-company write -> NotFound.
        let other = make_company(&store, "TU").await;
        let err = store
            .set_issue_execution_policy(other.id, issue.id, &json!({}))
            .await
            .expect_err("cross-company set");
        assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");
        // Snapshot stamp overwrites executionPolicy, keeps other keys.
        let run_id = seed_run(&store, company.id, agent.id, Some(issue.id)).await;
        store
            .stamp_run_execution_policy(company.id, agent.id, run_id, &json!({ "mode": "locked" }))
            .await
            .expect("stamp");
        let snapshot = store
            .get_run_context_snapshot(run_id)
            .await
            .expect("get snapshot")
            .expect("snapshot present");
        assert_eq!(snapshot["executionPolicy"], json!({ "mode": "locked" }));
        assert_eq!(snapshot["origin"], "test");
        // Re-stamp overwrites (never merges caller policy).
        store
            .stamp_run_execution_policy(company.id, agent.id, run_id, &json!({ "mode": "other" }))
            .await
            .expect("re-stamp");
        let snapshot = store
            .get_run_context_snapshot(run_id)
            .await
            .expect("get snapshot 2")
            .expect("present");
        assert_eq!(snapshot["executionPolicy"], json!({ "mode": "other" }));
        let err = store
            .stamp_run_execution_policy(company.id, agent.id, Uuid::now_v7(), &json!({}))
            .await
            .expect_err("missing run");
        assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");
        assert_eq!(
            store
                .get_run_context_snapshot(Uuid::now_v7())
                .await
                .expect("missing snapshot"),
            None
        );
    });
}

#[test]
fn responsibilities_area_owner_and_crud() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "RA").await;
        let owner = "user-1";
        let (area, created) = store
            .create_responsibility_area(
                company.id,
                owner,
                &NewArea {
                    title: "Ops",
                    description: Some("run ops"),
                    sort_order: 0,
                    status: "proposed",
                    source: "manual",
                    by_agent: None,
                },
            )
            .await
            .expect("create area");
        assert!(created);
        let area_id = Uuid::parse_str(area["id"].as_str().expect("id")).expect("uuid");
        // Duplicate live title -> existing row, created=false.
        let (again, created_again) = store
            .create_responsibility_area(
                company.id,
                owner,
                &NewArea {
                    title: "ops",
                    description: None,
                    sort_order: 0,
                    status: "active",
                    source: "manual",
                    by_agent: None,
                },
            )
            .await
            .expect("dup area");
        assert!(!created_again);
        assert_eq!(again["id"], area["id"]);
        // Activate-if-proposed fires once.
        let activated = store
            .activate_responsibility_area_if_proposed(company.id, owner, area_id)
            .await
            .expect("activate");
        assert_eq!(activated.expect("activated")["status"], "active");
        assert_eq!(
            store
                .activate_responsibility_area_if_proposed(company.id, owner, area_id)
                .await
                .expect("activate again"),
            None
        );
        // Responsibility under another owner's area -> Conflict.
        let err = store
            .create_responsibility(
                company.id,
                "user-2",
                &json!({ "title": "Nope", "areaId": area_id }),
            )
            .await
            .expect_err("owner invariant");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
        // Happy create + update sets confirmed_at on first active.
        let resp = store
            .create_responsibility(
                company.id,
                owner,
                &json!({
                    "title": "Keep lights on",
                    "areaId": area_id,
                    "metricKind": "percentage",
                    "metricUnit": "%",
                    "metricTarget": 90.0,
                    "metricCurrent": 95.0,
                }),
            )
            .await
            .expect("create responsibility");
        assert_eq!(resp["metricKind"], "percentage");
        assert!(resp["metricUpdatedAt"].is_string());
        let resp_id = Uuid::parse_str(resp["id"].as_str().expect("id")).expect("uuid");
        let updated = store
            .update_responsibility(
                company.id,
                resp_id,
                &json!({ "status": "active", "metricCurrent": 100.0 }),
                &Default::default(),
                None,
            )
            .await
            .expect("update responsibility");
        assert_eq!(updated["status"], "active");
        assert!(updated["confirmedAt"].is_string());
        assert_eq!(updated["metricCurrent"], 100.0);
        // List excludes let_go unless included.
        store
            .update_responsibility(
                company.id,
                resp_id,
                &json!({ "status": "let_go" }),
                &Default::default(),
                None,
            )
            .await
            .expect("let go");
        let listed = store
            .list_responsibilities(company.id, owner, false)
            .await
            .expect("list");
        assert!(listed.is_empty());
        let listed = store
            .list_responsibilities(company.id, owner, true)
            .await
            .expect("list incl");
        assert_eq!(listed.len(), 1);
        // Remove area moves responsibilities, then deletes.
        let (target, _) = store
            .create_responsibility_area(
                company.id,
                owner,
                &NewArea {
                    title: "Platform",
                    description: None,
                    sort_order: 1,
                    status: "active",
                    source: "manual",
                    by_agent: None,
                },
            )
            .await
            .expect("target area");
        let target_id = Uuid::parse_str(target["id"].as_str().expect("id")).expect("uuid");
        let removed = store
            .remove_responsibility_area(company.id, area_id, Some(target_id))
            .await
            .expect("remove area")
            .expect("removed row");
        assert_eq!(removed["movedResponsibilities"], 1);
        let moved = store.get_responsibility(resp_id).await.expect("moved row");
        assert_eq!(moved["areaId"], target["id"]);
        assert_eq!(
            store
                .remove_responsibility_area(company.id, area_id, None)
                .await
                .expect("remove again"),
            None
        );
    });
}

#[test]
fn responsibility_links_exactly_one_and_idempotent() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "RL").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let project = store
            .create_project(company.id, None, "Proj", None)
            .await
            .expect("project");
        let resp = store
            .create_responsibility(company.id, "user-1", &json!({ "title": "Own it" }))
            .await
            .expect("resp");
        let resp_id = Uuid::parse_str(resp["id"].as_str().expect("id")).expect("uuid");
        let (link, created) = store
            .link_responsibility(company.id, resp_id, "project", project.id)
            .await
            .expect("link");
        assert!(created);
        assert_eq!(link["projectId"], project.id.to_string());
        assert!(link["issueId"].is_null());
        let (again, created_again) = store
            .link_responsibility(company.id, resp_id, "project", project.id)
            .await
            .expect("relink");
        assert!(!created_again);
        assert_eq!(again["id"], link["id"]);
        let links = store
            .list_responsibility_links(resp_id)
            .await
            .expect("links");
        assert_eq!(links.len(), 1);
        // Bad target kind + missing target fail loud.
        let err = store
            .link_responsibility(company.id, resp_id, "banana", project.id)
            .await
            .expect_err("bad kind");
        assert!(matches!(err, StoreError::InvalidData(_, _)), "{err:?}");
        let err = store
            .link_responsibility(company.id, resp_id, "issue", Uuid::now_v7())
            .await
            .expect_err("missing issue");
        assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");
        let _ = agent;
        let link_id = Uuid::parse_str(link["id"].as_str().expect("id")).expect("uuid");
        let removed = store
            .unlink_responsibility(resp_id, link_id)
            .await
            .expect("unlink")
            .expect("removed");
        assert_eq!(removed["id"], link["id"]);
        assert_eq!(
            store
                .unlink_responsibility(resp_id, link_id)
                .await
                .expect("unlink again"),
            None
        );
    });
}
#[test]
fn decisions_claims_expire_and_stats() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "DC").await;
        let agent = make_agent(&store, company.id, "Decider").await;
        let issue = make_issue(&store, company.id, "Origin", Some(agent.id)).await;
        let run_id = seed_run(&store, company.id, agent.id, Some(issue.id)).await;
        // Provenance: run exists + company/agent match.
        let prov = store
            .get_run_provenance(run_id, company.id, agent.id)
            .await
            .expect("provenance")
            .expect("provenance row");
        assert_eq!(prov.0, Some(issue.id));
        assert_eq!(
            store
                .get_run_provenance(run_id, company.id, Uuid::now_v7())
                .await
                .expect("no prov"),
            None
        );
        let bundle = store
            .create_decision_bundle(company.id, agent.id, issue.id, run_id, "Bundle", "summary")
            .await
            .expect("bundle");
        let bundle_id = Uuid::parse_str(bundle["id"].as_str().expect("id")).expect("uuid");
        let options = json!([
            { "id": "approve", "label": "Approve", "effects": [] },
            { "id": "reject", "label": "Reject", "effects": [] },
        ]);
        let make = |title: &str, expires: &str, key: Option<&str>| {
            (title.to_owned(), expires.to_owned(), key.map(str::to_owned))
        };
        let mut ids: Vec<Uuid> = Vec::new();
        for (title, expires, key) in [
            make("First", "2999-01-01T00:00:00Z", Some("d-k1")),
            make("Second", "2999-01-01T00:00:00Z", None),
            make("Third", "2999-01-01T00:00:00Z", None),
            make("Old", "2020-01-01T00:00:00Z", None),
        ] {
            let decision = store
                .create_decision(
                    paperclip_domain::new_id(),
                    company.id,
                    Some(bundle_id),
                    agent.id,
                    issue.id,
                    run_id,
                    Some("r1"),
                    &title,
                    "body",
                    &options,
                    None,
                    &expires,
                    key.as_deref(),
                    "decision-spec-v1.deadbeef",
                    &json!({}),
                    "none",
                    &json!({ "source": "test" }),
                    &[issue.id],
                )
                .await
                .expect("create decision");
            assert_eq!(decision["status"], "open");
            assert!(decision["executionStatus"].is_null());
            ids.push(Uuid::parse_str(decision["id"].as_str().expect("id")).expect("uuid"));
        }
        // Idempotency-key lookup returns the first decision.
        let by_key = store
            .get_decision_by_idempotency_key(company.id, "d-k1")
            .await
            .expect("by key")
            .expect("row");
        assert_eq!(by_key["id"], ids[0].to_string());
        assert_eq!(
            store
                .count_open_decisions(company.id, agent.id)
                .await
                .expect("count"),
            4
        );
        // Decide the first; execution_status flips to running
        // (Phase 11 S3 claim lifecycle).
        let decided = store
            .claim_decision_decide(
                ids[0],
                "approve",
                &json!({}),
                "user-1",
                Some("decide-1"),
                false,
                None,
                &json!({ "source": "test" }),
            )
            .await
            .expect("decide");
        assert_eq!(decided["status"], "decided");
        assert_eq!(decided["chosenOptionId"], "approve");
        assert_eq!(decided["executionStatus"], "running");
        assert_eq!(decided["metadata"]["decideIdempotencyKey"], "decide-1");
        // Second claim conflicts.
        let err = store
            .claim_decision_decide(
                ids[0],
                "reject",
                &json!({}),
                "user-1",
                None,
                false,
                None,
                &json!({}),
            )
            .await
            .expect_err("double decide");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
        // Dismiss the second.
        let dismissed = store
            .claim_decision_dismiss(ids[1], "user-1", Some("no"), &json!({ "source": "test" }))
            .await
            .expect("dismiss");
        assert_eq!(dismissed["chosenOptionId"], "dismissed");
        assert_eq!(dismissed["executionStatus"], "succeeded");
        assert_eq!(dismissed["metadata"]["dismissed"], true);
        // Cancel the third twice (idempotent).
        let cancelled = store
            .claim_decision_cancel(ids[2], Some("user-1"), Some("withdrawn"), &json!({}))
            .await
            .expect("cancel");
        assert_eq!(cancelled["status"], "cancelled");
        assert_eq!(cancelled["metadata"]["cancelReason"], "withdrawn");
        let again = store
            .claim_decision_cancel(ids[2], None, None, &json!({}))
            .await
            .expect("re-cancel");
        assert_eq!(again["status"], "cancelled");
        // Lazy-expire the fourth only when due.
        assert!(
            store
                .expire_decision_if_due(ids[3], "2026-01-01T00:00:00Z", &json!({}))
                .await
                .expect("expire")
        );
        assert!(
            !store
                .expire_decision_if_due(ids[3], "2026-01-01T00:00:00Z", &json!({}))
                .await
                .expect("expire again")
        );
        let listed = store
            .list_decisions(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                Some("decided"),
                None,
                Some(issue.id),
                None,
                10,
            )
            .await
            .expect("list decided");
        assert_eq!(listed.len(), 2);
        let stats = store
            .decision_stats(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                None,
                None,
            )
            .await
            .expect("stats");
        assert_eq!(stats["totals"]["proposed"], 4);
        assert_eq!(stats["totals"]["accepted"], 1);
        assert_eq!(stats["totals"]["rejected"], 1);
        assert_eq!(stats["totals"]["expired"], 1);
        let groups = stats["groups"].as_array().expect("groups");
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0]["chosenOptions"][0]["optionId"], "approve");
    });
}

#[test]
fn cases_upsert_patch_events_and_links() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "CS").await;
        let agent = make_agent(&store, company.id, "Clerk").await;
        let issue = make_issue(&store, company.id, "Linked", Some(agent.id)).await;
        let (case, created) = store
            .create_case_upsert(
                company.id,
                &json!({
                    "caseType": "incident",
                    "key": "inc-1",
                    "title": "Outage",
                    "createdByAgentId": agent.id,
                }),
            )
            .await
            .expect("create case");
        assert!(created);
        assert_eq!(case["identifier"], "CS-C1");
        assert_eq!(case["caseNumber"], 1);
        assert_eq!(case["status"], "draft");
        let case_id = Uuid::parse_str(case["id"].as_str().expect("id")).expect("uuid");
        // Upsert same (type,key) updates and reports created=false.
        let (updated, created_again) = store
            .create_case_upsert(
                company.id,
                &json!({
                    "caseType": "incident",
                    "key": "inc-1",
                    "title": "Outage (updated)",
                    "status": "in_progress",
                }),
            )
            .await
            .expect("upsert case");
        assert!(!created_again);
        assert_eq!(updated["id"], case["id"]);
        assert_eq!(updated["title"], "Outage (updated)");
        assert_eq!(updated["caseNumber"], 1);
        // Null-key type creates a second case with next number.
        let (second, created_second) = store
            .create_case_upsert(
                company.id,
                &json!({ "caseType": "incident", "title": "Other" }),
            )
            .await
            .expect("second case");
        assert!(created_second);
        assert_eq!(second["identifier"], "CS-C2");
        // Types distinct-sorted; ref resolution by identifier (any case).
        assert_eq!(
            store
                .list_case_types(
                    company.id,
                    &paperclip_db::resource_visibility::ReadScope::System
                )
                .await
                .expect("types"),
            vec!["incident".to_owned()]
        );
        let by_ref = store
            .get_case_by_ref(company.id, "cs-c1")
            .await
            .expect("by ref")
            .expect("row");
        assert_eq!(by_ref["id"], case["id"]);
        // Patch to done stamps completed_at and writes status_changed.
        let patched = store
            .patch_case(company.id, case_id, &json!({ "status": "done" }))
            .await
            .expect("patch");
        assert_eq!(patched["status"], "done");
        assert!(patched["completedAt"].is_string());
        let events = store.list_case_events(case_id, 10).await.expect("events");
        let kinds: Vec<&str> = events.iter().filter_map(|e| e["kind"].as_str()).collect();
        assert!(kinds.contains(&"status_changed"), "{kinds:?}");
        assert!(kinds.contains(&"created"), "{kinds:?}");
        assert!(kinds.contains(&"updated"), "{kinds:?}");
        // Filters: type + status; unsupported label filter is loud.
        let filtered = store
            .list_cases(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &json!({ "status": "done" }),
                10,
                0,
            )
            .await
            .expect("filtered");
        assert_eq!(filtered.len(), 1);
        // Phase 11 S2.2: label filtering is supported via
        // `labelId`/`label`; an unknown label id yields an
        // empty list (upstream parity, not 422).
        let by_unknown_label = store
            .list_cases(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &json!({ "labelId": Uuid::now_v7() }),
                10,
                0,
            )
            .await
            .expect("unknown label filter");
        assert!(by_unknown_label.is_empty());
        let err = store
            .list_cases(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &json!({ "labelId": "not-a-uuid" }),
                10,
                0,
            )
            .await
            .expect_err("non-uuid label filter");
        assert!(matches!(err, StoreError::InvalidData(_, _)), "{err:?}");
        // Link is idempotent and writes one issue_linked event.
        let link = store
            .create_case_link(company.id, case_id, issue.id, "reference", true, None)
            .await
            .expect("link");
        let link_again = store
            .create_case_link(company.id, case_id, issue.id, "reference", true, None)
            .await
            .expect("relink");
        assert_eq!(link_again["id"], link["id"]);
        let for_issue = store
            .list_cases_for_issue(company.id, issue.id)
            .await
            .expect("for issue");
        assert_eq!(for_issue.len(), 1);
        let events = store
            .list_case_events(case_id, 50)
            .await
            .expect("events after link");
        let linked = events
            .iter()
            .filter(|e| e["kind"] == "issue_linked")
            .count();
        assert_eq!(linked, 1);
        // Cross-company case -> NotFound.
        let other = make_company(&store, "CT").await;
        let err = store
            .patch_case(other.id, case_id, &json!({ "title": "x" }))
            .await
            .expect_err("cross-company patch");
        assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");
        let _ = second;
    });
}
#[test]
fn plugin_bindings_sync_replace_and_list() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "PB").await;
        let secret_id = Uuid::now_v7();
        let stamp = "2026-01-01T00:00:00.000Z";
        sqlx::query(
            "INSERT INTO company_secrets (id, company_id, name, scope, ciphertext, version, \
             created_at, updated_at) VALUES (?, ?, 'api-key', 'company', 'ct', 1, ?, ?)",
        )
        .bind(secret_id.to_string())
        .bind(company.id.to_string())
        .bind(stamp)
        .bind(stamp)
        .execute(store.pool())
        .await
        .expect("seed secret");
        let refs = vec![
            json!({ "secretId": secret_id, "configPath": "api.token" }),
            json!({
                "secretId": secret_id,
                "configPath": "api.other",
                "versionSelector": "latest",
                "required": false,
                "label": "Other",
            }),
        ];
        store
            .sync_and_set_plugin_config("plugin-a", company.id, &json!({ "v": 1 }), &refs)
            .await
            .expect("sync");
        let bindings = store
            .list_plugin_secret_bindings(company.id, "plugin-a", secret_id, None)
            .await
            .expect("list bindings");
        assert_eq!(bindings.len(), 2);
        assert_eq!(bindings[0]["required"], false);
        assert_eq!(
            store
                .get_plugin_config("plugin-a", company.id)
                .await
                .expect("config"),
            Some(json!({ "v": 1 }))
        );
        // Re-sync replaces all bindings and the config atomically.
        store
            .sync_and_set_plugin_config(
                "plugin-a",
                company.id,
                &json!({ "v": 2 }),
                &[json!({ "secretId": secret_id, "configPath": "api.token" })],
            )
            .await
            .expect("re-sync");
        let after = store
            .list_plugin_secret_bindings(company.id, "plugin-a", secret_id, Some("api.other"))
            .await
            .expect("list after");
        assert!(after.is_empty());
        let kept = store
            .list_plugin_secret_bindings(company.id, "plugin-a", secret_id, Some("api.token"))
            .await
            .expect("kept");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0]["projectionClass"], "unclassified");
        assert_eq!(
            store
                .get_plugin_config("plugin-a", company.id)
                .await
                .expect("config 2"),
            Some(json!({ "v": 2 }))
        );
        // Unknown secret FK -> Conflict, config unchanged.
        let err = store
            .sync_and_set_plugin_config(
                "plugin-a",
                company.id,
                &json!({ "v": 3 }),
                &[json!({ "secretId": Uuid::now_v7(), "configPath": "x" })],
            )
            .await
            .expect_err("bad secret ref");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
        assert_eq!(
            store
                .get_plugin_config("plugin-a", company.id)
                .await
                .expect("config 3"),
            Some(json!({ "v": 2 }))
        );
    });
}

#[test]
fn routine_delivery_dedup_and_count() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "RD").await;
        let agent = make_agent(&store, company.id, "Runner").await;
        let issue = make_issue(&store, company.id, "Fired", Some(agent.id)).await;
        let routine = store
            .create_routine(
                company.id,
                "Nightly",
                None,
                None,
                Some(agent.id),
                IssuePriority::Medium,
            )
            .await
            .expect("routine");
        let routine_id = Uuid::parse_str(routine["id"].as_str().expect("id")).expect("uuid");
        let trigger_id = store
            .create_routine_trigger(
                company.id,
                routine_id,
                "webhook",
                None,
                None,
                None,
                Some("pub-1"),
            )
            .await
            .expect("trigger");
        let run_id = store
            .insert_routine_run(
                company.id,
                routine_id,
                Some(trigger_id),
                "webhook:github_hmac",
                Some(issue.id),
                "received",
                Some("delivery-1"),
                None,
            )
            .await
            .expect("insert run");
        let found = store
            .find_routine_run_by_delivery(
                company.id,
                routine_id,
                trigger_id,
                "webhook:github_hmac",
                "delivery-1",
            )
            .await
            .expect("find")
            .expect("found");
        assert_eq!(found["id"], run_id.to_string());
        assert_eq!(found["linkedIssueId"], issue.id.to_string());
        assert_eq!(
            store
                .find_routine_run_by_delivery(
                    company.id,
                    routine_id,
                    trigger_id,
                    "webhook:github_hmac",
                    "nope",
                )
                .await
                .expect("miss"),
            None
        );
        // Partial-unique backstop: same (trigger,key) conflicts.
        let err = store
            .insert_routine_run(
                company.id,
                routine_id,
                Some(trigger_id),
                "webhook:github_hmac",
                Some(issue.id),
                "received",
                Some("delivery-1"),
                None,
            )
            .await
            .expect_err("duplicate delivery");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
        assert_eq!(
            store
                .count_routine_runs_since(trigger_id, "2000-01-01T00:00:00Z")
                .await
                .expect("count since"),
            1
        );
        assert_eq!(
            store
                .count_routine_runs_since(trigger_id, "2999-01-01T00:00:00Z")
                .await
                .expect("count future"),
            0
        );
    });
}

#[test]
fn skills_star_comment_version_and_fork() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "SK").await;
        let agent = make_agent(&store, company.id, "Author").await;
        let skill_id = store
            .insert_company_skill(company.id, "greet", "Greet", "# Greet\nbody")
            .await
            .expect("insert skill");
        // Star: idempotent per actor, recount lands on the row.
        let starred = store
            .set_skill_star(company.id, skill_id, "agent", &agent.id.to_string(), true)
            .await
            .expect("star");
        assert_eq!(starred["starCount"], 1);
        let again = store
            .set_skill_star(company.id, skill_id, "agent", &agent.id.to_string(), true)
            .await
            .expect("re-star");
        assert_eq!(again["starCount"], 1);
        let user_star = store
            .set_skill_star(company.id, skill_id, "user", "user-9", true)
            .await
            .expect("user star");
        assert_eq!(user_star["starCount"], 2);
        let unstarred = store
            .set_skill_star(company.id, skill_id, "user", "user-9", false)
            .await
            .expect("unstar");
        assert_eq!(unstarred["starCount"], 1);
        let skill = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("skill row");
        assert_eq!(skill["starCount"], 1);
        // Comments: parent, update, soft delete.
        let parent = store
            .create_skill_comment(
                company.id,
                skill_id,
                "agent",
                &agent.id.to_string(),
                "parent",
                None,
            )
            .await
            .expect("parent comment");
        let parent_id = Uuid::parse_str(parent["id"].as_str().expect("id")).expect("uuid");
        let child = store
            .create_skill_comment(
                company.id,
                skill_id,
                "user",
                "user-9",
                "child",
                Some(parent_id),
            )
            .await
            .expect("child comment");
        assert_eq!(child["parentCommentId"], parent_id.to_string());
        let comments = store
            .list_skill_comments(company.id, skill_id)
            .await
            .expect("comments");
        assert_eq!(comments.len(), 2);
        let updated = store
            .update_skill_comment(company.id, skill_id, parent_id, "parent v2")
            .await
            .expect("update comment");
        assert_eq!(updated["body"], "parent v2");
        let deleted = store
            .delete_skill_comment(company.id, skill_id, parent_id)
            .await
            .expect("delete comment");
        assert!(deleted["deletedAt"].is_string());
        let comments = store
            .list_skill_comments(company.id, skill_id)
            .await
            .expect("comments after delete");
        assert_eq!(comments.len(), 1);
        // Replying under a deleted parent fails loud.
        let err = store
            .create_skill_comment(
                company.id,
                skill_id,
                "user",
                "user-9",
                "orphan",
                Some(parent_id),
            )
            .await
            .expect_err("deleted parent");
        assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");
        // Version snapshots: revision increments, current pointer moves.
        let v1 = store
            .create_skill_version_snapshot(
                company.id,
                skill_id,
                Some("first"),
                "agent",
                &agent.id.to_string(),
            )
            .await
            .expect("v1");
        assert_eq!(v1["revisionNumber"], 1);
        assert_eq!(v1["fileInventory"][0]["path"], "SKILL.md");
        assert_eq!(v1["fileInventory"][0]["content"], "# Greet\nbody");
        let v2 = store
            .create_skill_version_snapshot(company.id, skill_id, None, "user", "user-9")
            .await
            .expect("v2");
        assert_eq!(v2["revisionNumber"], 2);
        assert_eq!(v2["authorUserId"], "user-9");
        let skill = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("skill after versions");
        assert_eq!(skill["currentVersionId"], v2["id"]);
        let versions = store
            .list_skill_versions(company.id, skill_id)
            .await
            .expect("versions");
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0]["revisionNumber"], 2);
        let fetched = store
            .get_skill_version(
                company.id,
                skill_id,
                Uuid::parse_str(v1["id"].as_str().expect("id")).expect("uuid"),
            )
            .await
            .expect("fetch v1");
        assert_eq!(fetched["revisionNumber"], 1);
        // Fork (DB-only): new row, source fork_count+1, rev-1 snapshot.
        let fork = store
            .fork_skill_db_only(company.id, skill_id, "Greet Fork", "greet-fork")
            .await
            .expect("fork");
        assert_eq!(fork["forkedFromSkillId"], skill_id.to_string());
        assert_eq!(fork["key"], format!("company/{}/greet-fork", company.id));
        assert!(fork["currentVersionId"].is_string());
        let source = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("source after fork");
        assert_eq!(source["forkCount"], 1);
        assert_eq!(source["currentVersionId"], v2["id"]);
        let err = store
            .fork_skill_db_only(company.id, skill_id, "Again", "greet-fork")
            .await
            .expect_err("fork slug clash");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
    });
}

#[test]
fn fidelity_counts_seeded_rows() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "PF").await;
        let counts = store
            .portability_fidelity_counts(company.id)
            .await
            .expect("counts");
        assert_eq!(counts["issueBlockerRelations"], 0);
        assert_eq!(counts["issueDocuments"], 0);
        assert_eq!(counts["approvals"], 0);
        assert_eq!(counts["costEvents"], 0);
        assert_eq!(counts["activityLogEntries"], 0);
        store
            .log_activity(
                company.id,
                "user",
                "user-1",
                "test.action",
                "company",
                &company.id.to_string(),
                None,
                None,
                &json!({}),
            )
            .await
            .expect("activity");
        let counts = store
            .portability_fidelity_counts(company.id)
            .await
            .expect("counts 2");
        assert_eq!(counts["activityLogEntries"], 1);
    });
}
