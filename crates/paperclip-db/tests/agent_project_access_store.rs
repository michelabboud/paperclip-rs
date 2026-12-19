//! W3-05 store tests: additive agent project-access grants into
//! `agents.permissions.authorizationPolicy.trustBoundary.projectIds`
//! (parity-in-place JSON, no migration). In-memory SQLite only
//! (`Store::connect_memory`), created by each test itself.
//! Harness copied from agent_interactions_store.rs.

use std::collections::HashSet;
use std::future::Future;

use paperclip_db::{AddProjectAccessOutcome, Store, parse_trust_policy};
use paperclip_domain::{AdapterType, AgentRole};
use serde_json::{Value, json};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

async fn setup(store: &Store, prefix: &str, pending: bool) -> (Uuid, Uuid) {
    let cid = store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id;
    let agent = store
        .create_agent(
            cid,
            "Agent A",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            pending,
        )
        .await
        .expect("create agent");
    (cid, agent.id)
}

async fn make_project(store: &Store, cid: Uuid, name: &str) -> String {
    store
        .create_project(cid, None, name, None)
        .await
        .expect("create project")
        .id
        .to_string()
}

async fn set_permissions(store: &Store, agent_id: Uuid, raw: &str) {
    sqlx::query("UPDATE agents SET permissions = ? WHERE id = ?")
        .bind(raw)
        .bind(agent_id.to_string())
        .execute(store.pool())
        .await
        .expect("seed permissions");
}

async fn audit_rows(store: &Store, agent_id: Uuid) -> Vec<Value> {
    let rows = sqlx::query_scalar::<_, String>(
        "SELECT details FROM activity_log \
         WHERE action = 'agent.project_access_added' AND entity_id = ? ORDER BY created_at, id",
    )
    .bind(agent_id.to_string())
    .fetch_all(store.pool())
    .await
    .expect("read audit rows");
    rows.iter()
        .map(|d| serde_json::from_str(d).expect("details json"))
        .collect()
}

fn seeded(cid: Uuid, previous: &[&str]) -> String {
    json!({
        "canCreateAgents": false,
        "trustPreset": "low_trust_review",
        "authorizationPolicy": {
            "trustPreset": "low_trust_review",
            "customPolicy": { "preserve": true },
            "trustBoundary": {
                "mode": "low_trust_review",
                "companyId": cid.to_string(),
                "projectIds": previous,
                "issueIds": ["root-1"],
                "allowedToolClasses": ["git.read"],
            },
        },
    })
    .to_string()
}

fn readable(ids: &[&str]) -> HashSet<String> {
    ids.iter().map(|s| s.to_string()).collect()
}

#[test]
fn union_write_preserves_siblings_and_audits_once() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, agent) = setup(&store, "PA", false).await;
        let p1 = make_project(&store, cid, "P1").await;
        let p2 = make_project(&store, cid, "P2").await;
        set_permissions(&store, agent, &seeded(cid, &[&p1])).await;
        let outcome = store
            .add_agent_project_access(
                cid,
                agent,
                &[p2.clone(), p1.clone()],
                &readable(&[&p1, &p2]),
                "user-1",
            )
            .await
            .expect("add");
        let AddProjectAccessOutcome::Added { next, added } = &outcome else {
            panic!("expected Added, got {outcome:?}");
        };
        assert_eq!(next, &vec![p1.clone(), p2.clone()]);
        assert_eq!(added, &vec![p2.clone()]);
        let stored = store.get_agent_permissions(agent).await.expect("read back");
        assert_eq!(stored["canCreateAgents"], json!(false));
        assert_eq!(stored["trustPreset"], json!("low_trust_review"));
        let policy = &stored["authorizationPolicy"];
        assert_eq!(policy["customPolicy"], json!({ "preserve": true }));
        let boundary = &policy["trustBoundary"];
        assert_eq!(boundary["mode"], json!("low_trust_review"));
        assert_eq!(boundary["companyId"], json!(cid.to_string()));
        assert_eq!(boundary["projectIds"], json!([p1.clone(), p2.clone()]));
        assert_eq!(boundary["issueIds"], json!(["root-1"]));
        assert_eq!(boundary["allowedToolClasses"], json!(["git.read"]));
        let rows = audit_rows(&store, agent).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["addedProjectIds"], json!([p2.clone()]));
        assert_eq!(rows[0]["trustPreset"], json!("low_trust_review"));
    });
}

#[test]
fn boundary_created_when_absent_and_noop_readd_writes_nothing() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, agent) = setup(&store, "PB", false).await;
        let p1 = make_project(&store, cid, "P1").await;
        set_permissions(&store, agent, r#"{"trustPreset":"low_trust_review"}"#).await;
        let outcome = store
            .add_agent_project_access(
                cid,
                agent,
                std::slice::from_ref(&p1),
                &readable(&[&p1]),
                "user-1",
            )
            .await
            .expect("add creates boundary");
        assert!(
            matches!(outcome, AddProjectAccessOutcome::Added { .. }),
            "{outcome:?}"
        );
        let stored = store.get_agent_permissions(agent).await.expect("read back");
        let boundary = &stored["authorizationPolicy"]["trustBoundary"];
        assert_eq!(boundary["mode"], json!("low_trust_review"));
        assert_eq!(boundary["companyId"], json!(cid.to_string()));
        assert_eq!(boundary["projectIds"], json!([p1.clone()]));
        assert!(boundary.get("reviewPreset").is_none());

        let outcome = store
            .add_agent_project_access(
                cid,
                agent,
                std::slice::from_ref(&p1),
                &readable(&[&p1]),
                "user-1",
            )
            .await
            .expect("noop re-add");
        assert!(
            matches!(outcome, AddProjectAccessOutcome::NoChange { .. }),
            "{outcome:?}"
        );
        assert_eq!(audit_rows(&store, agent).await.len(), 1, "no audit on noop");
    });
}

#[test]
fn failure_outcomes_write_no_audit() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, pending) = setup(&store, "PC", true).await;
        let p1 = make_project(&store, cid, "P1").await;
        let outcome = store
            .add_agent_project_access(
                cid,
                pending,
                std::slice::from_ref(&p1),
                &readable(&[&p1]),
                "user-1",
            )
            .await
            .expect("pending");
        assert!(
            matches!(outcome, AddProjectAccessOutcome::PendingApproval),
            "{outcome:?}"
        );

        let (cid2, agent) = setup(&store, "PC2", false).await;
        let q1 = make_project(&store, cid2, "Q1").await;
        // Standard preset → PolicyChanged.
        set_permissions(&store, agent, r#"{"trustPreset":"standard"}"#).await;
        let outcome = store
            .add_agent_project_access(
                cid2,
                agent,
                std::slice::from_ref(&q1),
                &readable(&[&q1]),
                "user-1",
            )
            .await
            .expect("standard preset");
        assert!(
            matches!(outcome, AddProjectAccessOutcome::PolicyChanged),
            "{outcome:?}"
        );
        // Boundary company mismatch → PolicyChanged.
        set_permissions(
            &store,
            agent,
            &json!({
                "trustPreset": "low_trust_review",
                "authorizationPolicy": { "trustBoundary": {
                    "mode": "low_trust_review", "companyId": Uuid::new_v4().to_string()
                }},
            })
            .to_string(),
        )
        .await;
        let outcome = store
            .add_agent_project_access(
                cid2,
                agent,
                std::slice::from_ref(&q1),
                &readable(&[&q1]),
                "user-1",
            )
            .await
            .expect("company mismatch");
        assert!(
            matches!(outcome, AddProjectAccessOutcome::PolicyChanged),
            "{outcome:?}"
        );
        // Strict boundary unknown key → PolicyReview.
        set_permissions(
            &store,
            agent,
            r#"{"trustPreset":"low_trust_review","authorizationPolicy":{"trustBoundary":{"mode":"low_trust_review","bogus":1}}}"#,
        )
        .await;
        let outcome = store
            .add_agent_project_access(
                cid2,
                agent,
                std::slice::from_ref(&q1),
                &readable(&[&q1]),
                "user-1",
            )
            .await
            .expect("strict boundary");
        assert!(
            matches!(outcome, AddProjectAccessOutcome::PolicyReview),
            "{outcome:?}"
        );
        // Invalid JSON → PolicyReview.
        set_permissions(&store, agent, "not json").await;
        let outcome = store
            .add_agent_project_access(
                cid2,
                agent,
                std::slice::from_ref(&q1),
                &readable(&[&q1]),
                "user-1",
            )
            .await
            .expect("invalid json");
        assert!(
            matches!(outcome, AddProjectAccessOutcome::PolicyReview),
            "{outcome:?}"
        );
        // Foreign-company project → ProjectUnavailable.
        set_permissions(&store, agent, &seeded(cid2, &[])).await;
        let outcome = store
            .add_agent_project_access(
                cid2,
                agent,
                std::slice::from_ref(&p1),
                &readable(&[&p1]),
                "user-1",
            )
            .await
            .expect("foreign project");
        assert!(
            matches!(outcome, AddProjectAccessOutcome::ProjectUnavailable),
            "{outcome:?}"
        );
        // Existing but unreadable → ProjectUnreadable.
        let outcome = store
            .add_agent_project_access(
                cid2,
                agent,
                std::slice::from_ref(&q1),
                &HashSet::new(),
                "user-1",
            )
            .await
            .expect("unreadable project");
        assert!(
            matches!(outcome, AddProjectAccessOutcome::ProjectUnreadable),
            "{outcome:?}"
        );
        // Wrong company → NotFound.
        let outcome = store
            .add_agent_project_access(
                cid,
                agent,
                std::slice::from_ref(&q1),
                &readable(&[&q1]),
                "user-1",
            )
            .await
            .expect("wrong company");
        assert!(
            matches!(outcome, AddProjectAccessOutcome::NotFound),
            "{outcome:?}"
        );

        assert!(audit_rows(&store, pending).await.is_empty());
        assert!(audit_rows(&store, agent).await.is_empty());
    });
}

#[test]
fn parse_trust_policy_table() {
    assert_eq!(
        parse_trust_policy(&json!({})).expect("absent").project_ids,
        Vec::<String>::new()
    );
    assert!(parse_trust_policy(&json!({ "authorizationPolicy": {} })).is_some());
    let parsed = parse_trust_policy(&json!({
        "authorizationPolicy": { "trustBoundary": {
            "mode": "low_trust_review", "companyId": "c-1", "projectIds": ["p-1"]
        }}
    }))
    .expect("valid boundary");
    assert_eq!(parsed.boundary_company_id.as_deref(), Some("c-1"));
    assert_eq!(parsed.project_ids, vec!["p-1".to_owned()]);
    // Wrong mode, unknown key, wrong types, non-object sections → None.
    assert!(
        parse_trust_policy(
            &json!({ "authorizationPolicy": { "trustBoundary": { "mode": "standard" } } })
        )
        .is_none()
    );
    assert!(parse_trust_policy(&json!({ "authorizationPolicy": { "trustBoundary": { "mode": "low_trust_review", "x": 1 } } })).is_none());
    assert!(parse_trust_policy(&json!({ "authorizationPolicy": { "trustBoundary": { "mode": "low_trust_review", "projectIds": "p-1" } } })).is_none());
    assert!(parse_trust_policy(&json!({ "authorizationPolicy": { "trustBoundary": { "mode": "low_trust_review", "issueIds": [1] } } })).is_none());
    assert!(parse_trust_policy(&json!({ "authorizationPolicy": "nope" })).is_none());
    assert!(parse_trust_policy(&json!("nope")).is_none());
    // Unknown policy-level keys are fine (catchall).
    assert!(parse_trust_policy(&json!({ "authorizationPolicy": { "custom": 1, "trustBoundary": { "mode": "low_trust_review" } } })).is_some());
}
