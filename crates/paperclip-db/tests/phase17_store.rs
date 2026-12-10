//! Phase 17 Y2 DB-half store tests (contract
//! `docs/plans/2026-12-09-phase17-contract.md` section 5.2
//! pin 3 (store ops) and pin 6 (store matrix); migration
//! 0043 `company_secret_proposals`).
//!
//! In-memory SQLite only (`Store::connect_memory`), created
//! by each test itself. These pin the 0043 DDL shape CHECKs
//! and FK cascades, the proposal CRUD/list/quota/sweep ops,
//! the pending-only transition + scrub + dependent cascade,
//! the mark-approved CAS, the binding-approval transaction
//! (adapterConfig `secret_ref` + binding row, conflict
//! rollback, snapshot revalidation), the ancestor walk, and
//! the run-origin issue lookup. Route-level coverage is
//! Lane S's `routes_secrets_phase17.rs`.

use std::future::Future;

use paperclip_db::{
    NewIssue, NewSecret, NewSecretProposal, SecretProposalRow, Store, StoreError, StoreResult,
    secret_proposal_from,
};
use paperclip_domain::{AdapterType, Agent, AgentRole, Company, IssuePriority};
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const STAMP: &str = "2026-06-01T12:00:00.000Z";

fn ts(value: &str) -> OffsetDateTime {
    OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .expect("rfc3339 stamp")
}

async fn make_company(store: &Store, prefix: &str) -> Company {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
}

async fn make_agent_cfg(
    store: &Store,
    company_id: Uuid,
    name: &str,
    adapter_config: Value,
) -> Agent {
    store
        .create_agent(
            company_id,
            name,
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &adapter_config,
            Some("user-1"),
            false,
        )
        .await
        .expect("create agent")
}

async fn make_agent(store: &Store, company_id: Uuid, name: &str) -> Agent {
    make_agent_cfg(store, company_id, name, json!({})).await
}

async fn set_reports_to(store: &Store, agent_id: Uuid, reports_to: Option<Uuid>) {
    sqlx::query("UPDATE agents SET reports_to = ? WHERE id = ?")
        .bind(reports_to.map(|id| id.to_string()))
        .bind(agent_id.to_string())
        .execute(store.pool())
        .await
        .expect("set reports_to");
}

async fn seed_run(store: &Store, company_id: Uuid, agent_id: Uuid) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, \
         status, finished_at, context_snapshot, created_at, updated_at) \
         VALUES (?, ?, ?, 'company', 'running', NULL, NULL, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(agent_id.to_string())
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed run");
    id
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

fn new_secret_proposal(
    company_id: Uuid,
    proposer: Uuid,
    run_id: Uuid,
    created: OffsetDateTime,
    expires: OffsetDateTime,
) -> NewSecretProposal {
    NewSecretProposal {
        company_id,
        kind: "secret".to_owned(),
        status: "pending".to_owned(),
        proposed_name: Some("acme/api_key".to_owned()),
        proposed_key: Some("api_key".to_owned()),
        proposed_description: Some("desc".to_owned()),
        justification: "need it".to_owned(),
        value_ciphertext: Some("ciphertext-value".to_owned()),
        value_fingerprint_sha256: Some("fp-sha".to_owned()),
        value_length: Some(15),
        secret_id: None,
        secret_proposal_id: None,
        target_type: None,
        target_id: None,
        config_path: None,
        projection_class: "unclassified".to_owned(),
        binding_target_policy_snapshot: None,
        proposer_ancestor_ids_snapshot: None,
        target_ancestor_ids_snapshot: None,
        proposed_by_agent_id: proposer,
        origin_issue_id: None,
        origin_run_id: run_id,
        interaction_id: None,
        resolved_by_user_id: None,
        resolved_at: None,
        resolution_reason: None,
        created_secret_id: None,
        applied_binding_config_path: None,
        ciphertext_scrubbed_at: None,
        expires_at: expires,
        created_at: created,
        updated_at: created,
    }
}

#[allow(clippy::too_many_arguments)]
fn new_binding_proposal(
    company_id: Uuid,
    proposer: Uuid,
    target: Uuid,
    run_id: Uuid,
    secret_id: Option<Uuid>,
    secret_proposal_id: Option<Uuid>,
    config_path: &str,
    target_ancestors: Vec<Uuid>,
    created: OffsetDateTime,
    expires: OffsetDateTime,
) -> NewSecretProposal {
    let ancestor_text =
        |ids: &[Uuid]| json!(ids.iter().map(|id| id.to_string()).collect::<Vec<_>>()).to_string();
    NewSecretProposal {
        company_id,
        kind: "binding".to_owned(),
        status: "pending".to_owned(),
        proposed_name: None,
        proposed_key: None,
        proposed_description: None,
        justification: "bind it".to_owned(),
        value_ciphertext: None,
        value_fingerprint_sha256: None,
        value_length: None,
        secret_id,
        secret_proposal_id,
        target_type: Some("agent".to_owned()),
        target_id: Some(target),
        config_path: Some(config_path.to_owned()),
        projection_class: "unclassified".to_owned(),
        binding_target_policy_snapshot: Some("self_and_reports".to_owned()),
        proposer_ancestor_ids_snapshot: Some(ancestor_text(&[])),
        target_ancestor_ids_snapshot: Some(ancestor_text(&target_ancestors)),
        proposed_by_agent_id: proposer,
        origin_issue_id: None,
        origin_run_id: run_id,
        interaction_id: None,
        resolved_by_user_id: None,
        resolved_at: None,
        resolution_reason: None,
        created_secret_id: None,
        applied_binding_config_path: None,
        ciphertext_scrubbed_at: None,
        expires_at: expires,
        created_at: created,
        updated_at: created,
    }
}

fn proposal_ids(rows: &[SecretProposalRow]) -> Vec<Uuid> {
    rows.iter().map(|row| row.id).collect()
}

#[test]
fn proposal_ddl_shape_checks_reject_bad_rows() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P17A").await;
        let agent = make_agent(&store, company.id, "Boss").await;
        let run_id = seed_run(&store, company.id, agent.id).await;
        let secret_id = make_secret(&store, company.id, "api_key").await;
        let created = ts("2026-06-01T10:00:00.000Z");
        let expires = ts("2026-06-15T10:00:00.000Z");
        let dep = store
            .create_secret_proposal(&new_secret_proposal(
                company.id, agent.id, run_id, created, expires,
            ))
            .await
            .expect("valid prerequisite");
        let assert_rejected = |result: StoreResult<SecretProposalRow>, why: &str| {
            let err = result.expect_err(why);
            assert!(
                matches!(err, StoreError::Conflict(_) | StoreError::Database(_)),
                "{why}: {err:?}"
            );
        };
        // Secret kind without a proposed name.
        let mut no_name = new_secret_proposal(company.id, agent.id, run_id, created, expires);
        no_name.proposed_name = None;
        assert_rejected(
            store.create_secret_proposal(&no_name).await,
            "secret without name",
        );
        // Binding with BOTH references.
        let both = new_binding_proposal(
            company.id,
            agent.id,
            agent.id,
            run_id,
            Some(secret_id),
            Some(dep.id),
            "env.API_KEY",
            vec![],
            created,
            expires,
        );
        assert_rejected(
            store.create_secret_proposal(&both).await,
            "binding both refs",
        );
        // Binding with target_type other than 'agent'.
        let mut wrong_target = new_binding_proposal(
            company.id,
            agent.id,
            agent.id,
            run_id,
            Some(secret_id),
            None,
            "env.API_KEY",
            vec![],
            created,
            expires,
        );
        wrong_target.target_type = Some("project".to_owned());
        assert_rejected(
            store.create_secret_proposal(&wrong_target).await,
            "binding target_type project",
        );
        // Binding with NO reference.
        let neither = new_binding_proposal(
            company.id,
            agent.id,
            agent.id,
            run_id,
            None,
            None,
            "env.API_KEY",
            vec![],
            created,
            expires,
        );
        assert_rejected(
            store.create_secret_proposal(&neither).await,
            "binding no refs",
        );
    });
}

#[test]
fn proposal_create_get_roundtrip_projection_and_secret_delete_cascade() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P17B").await;
        let other_company = make_company(&store, "P17C").await;
        let agent = make_agent(&store, company.id, "Boss").await;
        let run_id = seed_run(&store, company.id, agent.id).await;
        let created = ts("2026-06-01T10:00:00.000Z");
        let expires = ts("2026-06-15T10:00:00.000Z");
        let created_row = store
            .create_secret_proposal(&new_secret_proposal(
                company.id, agent.id, run_id, created, expires,
            ))
            .await
            .expect("create secret proposal");
        let fetched = store
            .get_secret_proposal(company.id, created_row.id)
            .await
            .expect("get proposal")
            .expect("proposal present");
        assert_eq!(fetched, created_row);
        assert_eq!(fetched.kind, "secret");
        assert_eq!(fetched.status, "pending");
        assert_eq!(
            fetched.value_ciphertext.as_deref(),
            Some("ciphertext-value")
        );
        assert_eq!(fetched.value_fingerprint_sha256.as_deref(), Some("fp-sha"));
        assert_eq!(fetched.value_length, Some(15));
        assert_eq!(fetched.proposed_by_agent_id, agent.id);
        assert_eq!(fetched.origin_run_id, run_id);
        // The DB projection never carries ciphertext or
        // snapshots, but does carry fingerprint + length.
        let projection = secret_proposal_from(&fetched).expect("projection");
        let object = projection.as_object().expect("projection object");
        for forbidden in [
            "valueCiphertext",
            "bindingTargetPolicySnapshot",
            "proposerAncestorIdsSnapshot",
            "targetAncestorIdsSnapshot",
        ] {
            assert!(!object.contains_key(forbidden), "{forbidden} leaked");
        }
        assert_eq!(projection["valueFingerprintSha256"], json!("fp-sha"));
        assert_eq!(projection["valueLength"], json!(15));
        assert_eq!(projection["kind"], json!("secret"));
        assert!(!projection.to_string().contains("ciphertext-value"));
        // Cross-company and missing ids read as absent.
        assert!(
            store
                .get_secret_proposal(other_company.id, created_row.id)
                .await
                .expect("cross-company get")
                .is_none()
        );
        assert!(
            store
                .get_secret_proposal(company.id, Uuid::now_v7())
                .await
                .expect("missing get")
                .is_none()
        );
        // Hard-deleting the referenced secret cascades the
        // binding proposal away (0043 secret_id FK).
        let secret_id = make_secret(&store, company.id, "cascade_key").await;
        let binding = store
            .create_secret_proposal(&new_binding_proposal(
                company.id,
                agent.id,
                agent.id,
                run_id,
                Some(secret_id),
                None,
                "env.CASCADE_KEY",
                vec![],
                created,
                expires,
            ))
            .await
            .expect("create binding proposal");
        store.delete_secret(secret_id).await.expect("delete secret");
        assert!(
            store
                .get_secret_proposal(company.id, binding.id)
                .await
                .expect("get cascaded binding")
                .is_none()
        );
    });
}

#[test]
fn proposal_lists_agent_visibility_and_board_filters() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P17D").await;
        let other_company = make_company(&store, "P17E").await;
        let boss = make_agent(&store, company.id, "Boss").await;
        let worker = make_agent(&store, company.id, "Worker").await;
        let stranger = make_agent(&store, company.id, "Stranger").await;
        let run_id = seed_run(&store, company.id, boss.id).await;
        let secret_id = make_secret(&store, company.id, "list_key").await;
        let expires = ts("2026-06-15T10:00:00.000Z");
        let secret_prop = store
            .create_secret_proposal(&new_secret_proposal(
                company.id,
                boss.id,
                run_id,
                ts("2026-06-01T10:00:00.000Z"),
                expires,
            ))
            .await
            .expect("secret proposal");
        let binding_worker = store
            .create_secret_proposal(&new_binding_proposal(
                company.id,
                boss.id,
                worker.id,
                run_id,
                Some(secret_id),
                None,
                "env.LIST_KEY",
                vec![boss.id],
                ts("2026-06-01T11:00:00.000Z"),
                expires,
            ))
            .await
            .expect("binding to worker");
        let binding_stranger = store
            .create_secret_proposal(&new_binding_proposal(
                company.id,
                boss.id,
                stranger.id,
                run_id,
                Some(secret_id),
                None,
                "env.LIST_KEY",
                vec![boss.id],
                ts("2026-06-01T12:00:00.000Z"),
                expires,
            ))
            .await
            .expect("binding to stranger");
        let other_agent = make_agent(&store, other_company.id, "Other boss").await;
        let other_run = seed_run(&store, other_company.id, other_agent.id).await;
        store
            .create_secret_proposal(&new_secret_proposal(
                other_company.id,
                other_agent.id,
                other_run,
                ts("2026-06-01T12:00:00.000Z"),
                expires,
            ))
            .await
            .expect("other company proposal");
        // Agent list: proposer sees own rows (created DESC);
        // a targeted binding is visible to its target only;
        // the other company's row never leaks across.
        let boss_rows = store
            .list_secret_proposals_for_agent(company.id, boss.id, 100, 0)
            .await
            .expect("boss list");
        assert_eq!(
            proposal_ids(&boss_rows),
            vec![binding_stranger.id, binding_worker.id, secret_prop.id]
        );
        let worker_rows = store
            .list_secret_proposals_for_agent(company.id, worker.id, 100, 0)
            .await
            .expect("worker list");
        assert_eq!(proposal_ids(&worker_rows), vec![binding_worker.id]);
        let stranger_rows = store
            .list_secret_proposals_for_agent(company.id, stranger.id, 100, 0)
            .await
            .expect("stranger list");
        assert_eq!(proposal_ids(&stranger_rows), vec![binding_stranger.id]);
        assert!(
            store
                .list_secret_proposals_for_agent(other_company.id, boss.id, 100, 0)
                .await
                .expect("cross-company list")
                .is_empty()
        );
        // Board list: no filter, status filter, unknown status.
        let board_all = store
            .list_secret_proposals_for_board(company.id, None, false, 100, 0)
            .await
            .expect("board all");
        assert_eq!(board_all.len(), 3);
        let board_pending = store
            .list_secret_proposals_for_board(company.id, Some("pending"), false, 100, 0)
            .await
            .expect("board pending");
        assert_eq!(board_pending.len(), 3);
        assert!(
            store
                .list_secret_proposals_for_board(company.id, Some("bogus"), false, 100, 0)
                .await
                .expect("board bogus status")
                .is_empty()
        );
        // Pagination slices the created DESC order.
        let page = store
            .list_secret_proposals_for_board(company.id, None, false, 2, 0)
            .await
            .expect("board page 1");
        assert_eq!(
            proposal_ids(&page),
            vec![binding_stranger.id, binding_worker.id]
        );
        let page_two = store
            .list_secret_proposals_for_board(company.id, None, false, 2, 2)
            .await
            .expect("board page 2");
        assert_eq!(proposal_ids(&page_two), vec![secret_prop.id]);
        // Resolved order: the resolved row first, then the
        // undecided rows by created DESC.
        store
            .transition_secret_proposal(
                company.id,
                binding_worker.id,
                "rejected",
                Some("user-1"),
                Some("no"),
            )
            .await
            .expect("reject binding");
        let rejected = store
            .list_secret_proposals_for_board(company.id, Some("rejected"), false, 100, 0)
            .await
            .expect("board rejected");
        assert_eq!(proposal_ids(&rejected), vec![binding_worker.id]);
        let resolved_order = store
            .list_secret_proposals_for_board(company.id, None, true, 100, 0)
            .await
            .expect("board resolved order");
        assert_eq!(
            proposal_ids(&resolved_order),
            vec![binding_worker.id, binding_stranger.id, secret_prop.id]
        );
    });
}

#[test]
fn proposal_transition_pending_only_scrubs_and_cascades_dependents() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P17F").await;
        let boss = make_agent(&store, company.id, "Boss").await;
        let worker = make_agent(&store, company.id, "Worker").await;
        let run_id = seed_run(&store, company.id, boss.id).await;
        let secret_id = make_secret(&store, company.id, "dep_key").await;
        let created = ts("2026-06-01T10:00:00.000Z");
        let expires = ts("2026-06-15T10:00:00.000Z");
        let prerequisite = store
            .create_secret_proposal(&new_secret_proposal(
                company.id, boss.id, run_id, created, expires,
            ))
            .await
            .expect("prerequisite secret proposal");
        let dependent_one = store
            .create_secret_proposal(&new_binding_proposal(
                company.id,
                boss.id,
                worker.id,
                run_id,
                None,
                Some(prerequisite.id),
                "env.DEP_ONE",
                vec![boss.id],
                created,
                expires,
            ))
            .await
            .expect("dependent one");
        let dependent_two = store
            .create_secret_proposal(&new_binding_proposal(
                company.id,
                boss.id,
                worker.id,
                run_id,
                None,
                Some(prerequisite.id),
                "env.DEP_TWO",
                vec![boss.id],
                created,
                expires,
            ))
            .await
            .expect("dependent two");
        let independent = store
            .create_secret_proposal(&new_binding_proposal(
                company.id,
                boss.id,
                worker.id,
                run_id,
                Some(secret_id),
                None,
                "env.INDEP",
                vec![boss.id],
                created,
                expires,
            ))
            .await
            .expect("independent binding");
        // Rejecting the secret prerequisite scrubs it and
        // cascade-rejects both pending dependents.
        let rejected = store
            .transition_secret_proposal(
                company.id,
                prerequisite.id,
                "rejected",
                Some("user-1"),
                Some("not approved"),
            )
            .await
            .expect("reject prerequisite");
        assert_eq!(rejected.status, "rejected");
        assert_eq!(rejected.value_ciphertext, None);
        assert!(rejected.ciphertext_scrubbed_at.is_some());
        assert!(rejected.resolved_at.is_some());
        assert_eq!(rejected.resolved_by_user_id.as_deref(), Some("user-1"));
        assert_eq!(rejected.resolution_reason.as_deref(), Some("not approved"));
        for dependent_id in [dependent_one.id, dependent_two.id] {
            let dependent = store
                .get_secret_proposal(company.id, dependent_id)
                .await
                .expect("get dependent")
                .expect("dependent present");
            assert_eq!(dependent.status, "rejected");
            assert_eq!(
                dependent.resolution_reason.as_deref(),
                Some(
                    format!("Dependent secret proposal {} was rejected", prerequisite.id).as_str()
                )
            );
            assert_eq!(dependent.resolved_by_user_id.as_deref(), Some("user-1"));
            assert!(dependent.ciphertext_scrubbed_at.is_some());
        }
        let untouched = store
            .get_secret_proposal(company.id, independent.id)
            .await
            .expect("get independent")
            .expect("independent present");
        assert_eq!(untouched.status, "pending");
        // Pending-only: a second transition conflicts.
        let again = store
            .transition_secret_proposal(
                company.id,
                prerequisite.id,
                "rejected",
                Some("user-1"),
                Some("again"),
            )
            .await
            .expect_err("double transition");
        assert!(
            matches!(again, StoreError::Conflict(ref message) if message.contains("Only pending proposals can be resolved")),
            "{again:?}"
        );
        // Missing proposal: NotFound. Approved via this op:
        // InvalidData.
        let missing = store
            .transition_secret_proposal(
                company.id,
                Uuid::now_v7(),
                "rejected",
                Some("user-1"),
                Some("no"),
            )
            .await
            .expect_err("missing transition");
        assert!(matches!(missing, StoreError::NotFound(_)), "{missing:?}");
        let bad_status = store
            .transition_secret_proposal(
                company.id,
                independent.id,
                "approved",
                Some("user-1"),
                None,
            )
            .await
            .expect_err("approved transition");
        assert!(
            matches!(bad_status, StoreError::InvalidData(_, _)),
            "{bad_status:?}"
        );
    });
}

#[test]
fn proposal_quota_counts_and_sweep_only_due_pendings() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P17G").await;
        let other_company = make_company(&store, "P17H").await;
        let boss = make_agent(&store, company.id, "Boss").await;
        let run_id = seed_run(&store, company.id, boss.id).await;
        let due_one = store
            .create_secret_proposal(&new_secret_proposal(
                company.id,
                boss.id,
                run_id,
                ts("2026-06-01T10:00:00.000Z"),
                ts("2026-06-02T00:00:00.000Z"),
            ))
            .await
            .expect("due one");
        let due_two = store
            .create_secret_proposal(&new_secret_proposal(
                company.id,
                boss.id,
                run_id,
                ts("2026-06-01T11:00:00.000Z"),
                ts("2026-06-02T01:00:00.000Z"),
            ))
            .await
            .expect("due two");
        let future = store
            .create_secret_proposal(&new_secret_proposal(
                company.id,
                boss.id,
                run_id,
                ts("2026-06-01T12:00:00.000Z"),
                ts("2999-01-01T00:00:00.000Z"),
            ))
            .await
            .expect("future");
        let rejected = store
            .create_secret_proposal(&new_secret_proposal(
                company.id,
                boss.id,
                run_id,
                ts("2026-06-01T13:00:00.000Z"),
                ts("2999-01-01T00:00:00.000Z"),
            ))
            .await
            .expect("to reject");
        store
            .transition_secret_proposal(
                company.id,
                rejected.id,
                "rejected",
                Some("user-1"),
                Some("no"),
            )
            .await
            .expect("reject one");
        // Quota counts: pending excludes the rejected row;
        // recent counts every status at/after `since`.
        assert_eq!(
            store
                .count_pending_secret_proposals(company.id, boss.id)
                .await
                .expect("pending count"),
            3
        );
        assert_eq!(
            store
                .count_recent_secret_proposals(company.id, boss.id, "2026-06-01T10:00:00.000Z")
                .await
                .expect("recent count"),
            4
        );
        assert_eq!(
            store
                .count_recent_secret_proposals(company.id, boss.id, "2027-01-01T00:00:00.000Z")
                .await
                .expect("recent count empty"),
            0
        );
        assert_eq!(
            store
                .count_pending_secret_proposals(other_company.id, boss.id)
                .await
                .expect("pending count cross-company"),
            0
        );
        // Sweep selects only due pendings, earliest expiry
        // first, bounded by limit; it mutates nothing itself.
        let due = store
            .sweep_expired_secret_proposals(Some(company.id), "2026-06-03T00:00:00.000Z", 100)
            .await
            .expect("sweep due");
        assert_eq!(
            due,
            vec![(due_one.id, company.id), (due_two.id, company.id)]
        );
        let bounded = store
            .sweep_expired_secret_proposals(Some(company.id), "2026-06-03T00:00:00.000Z", 1)
            .await
            .expect("sweep bounded");
        assert_eq!(bounded, vec![(due_one.id, company.id)]);
        assert!(
            store
                .sweep_expired_secret_proposals(
                    Some(other_company.id),
                    "2026-06-03T00:00:00.000Z",
                    100,
                )
                .await
                .expect("sweep cross-company")
                .is_empty()
        );
        // Server loop: transition each due pair to expired.
        for (proposal_id, owner_company) in due {
            store
                .transition_secret_proposal(
                    owner_company,
                    proposal_id,
                    "expired",
                    None,
                    Some("Pending proposal expired"),
                )
                .await
                .expect("expire due proposal");
        }
        let expired_row = store
            .get_secret_proposal(company.id, due_one.id)
            .await
            .expect("get expired")
            .expect("expired present");
        assert_eq!(expired_row.status, "expired");
        assert_eq!(expired_row.value_ciphertext, None);
        assert_eq!(
            expired_row.resolution_reason.as_deref(),
            Some("Pending proposal expired")
        );
        // The future proposal is untouched and no longer due
        // rows remain.
        assert_eq!(
            store
                .get_secret_proposal(company.id, future.id)
                .await
                .expect("get future")
                .expect("future present")
                .status,
            "pending"
        );
        assert!(
            store
                .sweep_expired_secret_proposals(Some(company.id), "2026-06-03T00:00:00.000Z", 100,)
                .await
                .expect("sweep after expire")
                .is_empty()
        );
    });
}

#[test]
fn proposal_ancestors_cycle_safe_and_missing_not_found() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P17I").await;
        let other_company = make_company(&store, "P17J").await;
        let boss = make_agent(&store, company.id, "Boss").await;
        let worker = make_agent(&store, company.id, "Worker").await;
        let leaf = make_agent(&store, company.id, "Leaf").await;
        set_reports_to(&store, worker.id, Some(boss.id)).await;
        set_reports_to(&store, leaf.id, Some(worker.id)).await;
        assert_eq!(
            store
                .list_agent_ancestors(company.id, leaf.id)
                .await
                .expect("leaf ancestors"),
            vec![worker.id, boss.id]
        );
        assert_eq!(
            store
                .list_agent_ancestors(company.id, worker.id)
                .await
                .expect("worker ancestors"),
            vec![boss.id]
        );
        assert!(
            store
                .list_agent_ancestors(company.id, boss.id)
                .await
                .expect("boss ancestors")
                .is_empty()
        );
        // A reports_to cycle terminates via the seen set.
        set_reports_to(&store, boss.id, Some(leaf.id)).await;
        assert_eq!(
            store
                .list_agent_ancestors(company.id, leaf.id)
                .await
                .expect("cyclic ancestors"),
            vec![worker.id, boss.id]
        );
        assert_eq!(
            store
                .list_agent_ancestors(company.id, boss.id)
                .await
                .expect("cyclic boss ancestors"),
            vec![leaf.id, worker.id]
        );
        // Missing and cross-company agents are NotFound.
        let missing = store
            .list_agent_ancestors(company.id, Uuid::now_v7())
            .await
            .expect_err("missing agent ancestors");
        assert!(matches!(missing, StoreError::NotFound(_)), "{missing:?}");
        let cross = store
            .list_agent_ancestors(other_company.id, leaf.id)
            .await
            .expect_err("cross-company ancestors");
        assert!(matches!(cross, StoreError::NotFound(_)), "{cross:?}");
    });
}

#[test]
fn proposal_mark_approved_scrubs_and_cas() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P17K").await;
        let boss = make_agent(&store, company.id, "Boss").await;
        let run_id = seed_run(&store, company.id, boss.id).await;
        let secret_id = make_secret(&store, company.id, "approved_key").await;
        let proposal = store
            .create_secret_proposal(&new_secret_proposal(
                company.id,
                boss.id,
                run_id,
                ts("2026-06-01T10:00:00.000Z"),
                ts("2999-01-01T00:00:00.000Z"),
            ))
            .await
            .expect("secret proposal");
        let approved = store
            .mark_secret_proposal_approved(company.id, proposal.id, "user-1", Some(secret_id), None)
            .await
            .expect("mark approved");
        assert_eq!(approved.status, "approved");
        assert_eq!(approved.value_ciphertext, None);
        assert!(approved.ciphertext_scrubbed_at.is_some());
        assert!(approved.resolved_at.is_some());
        assert_eq!(approved.resolved_by_user_id.as_deref(), Some("user-1"));
        assert_eq!(approved.created_secret_id, Some(secret_id));
        assert_eq!(approved.applied_binding_config_path, None);
        let again = store
            .mark_secret_proposal_approved(company.id, proposal.id, "user-1", Some(secret_id), None)
            .await
            .expect_err("double mark approved");
        assert!(
            matches!(again, StoreError::Conflict(ref message) if message == "Proposal is no longer pending"),
            "{again:?}"
        );
        let missing = store
            .mark_secret_proposal_approved(
                company.id,
                Uuid::now_v7(),
                "user-1",
                Some(secret_id),
                None,
            )
            .await
            .expect_err("missing mark approved");
        assert!(matches!(missing, StoreError::NotFound(_)), "{missing:?}");
    });
}

#[test]
fn proposal_get_issue_id_for_run_matches_execution_or_checkout() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P17L").await;
        let other_company = make_company(&store, "P17M").await;
        let boss = make_agent(&store, company.id, "Boss").await;
        let run_one = seed_run(&store, company.id, boss.id).await;
        let run_two = seed_run(&store, company.id, boss.id).await;
        let make_issue = |title: &str| {
            let store = store.clone();
            let title = title.to_owned();
            async move {
                store
                    .create_issue(
                        company.id,
                        NewIssue {
                            project_id: None,
                            goal_id: None,
                            parent_id: None,
                            title,
                            description: None,
                            priority: IssuePriority::Medium,
                            assignee_agent_id: None,
                            assignee_user_id: None,
                            blocked_by_issue_ids: vec![],
                        },
                    )
                    .await
                    .expect("create issue")
            }
        };
        let execution_issue = make_issue("Execution issue").await;
        sqlx::query("UPDATE issues SET execution_run_id = ? WHERE id = ?")
            .bind(run_one.to_string())
            .bind(execution_issue.id.to_string())
            .execute(store.pool())
            .await
            .expect("set execution run");
        let checkout_issue = make_issue("Checkout issue").await;
        sqlx::query("UPDATE issues SET checkout_run_id = ? WHERE id = ?")
            .bind(run_two.to_string())
            .bind(checkout_issue.id.to_string())
            .execute(store.pool())
            .await
            .expect("set checkout run");
        assert_eq!(
            store
                .get_issue_id_for_run(company.id, run_one)
                .await
                .expect("execution lookup"),
            Some(execution_issue.id)
        );
        assert_eq!(
            store
                .get_issue_id_for_run(company.id, run_two)
                .await
                .expect("checkout lookup"),
            Some(checkout_issue.id)
        );
        assert_eq!(
            store
                .get_issue_id_for_run(company.id, Uuid::now_v7())
                .await
                .expect("unknown run"),
            None
        );
        assert_eq!(
            store
                .get_issue_id_for_run(other_company.id, run_one)
                .await
                .expect("cross-company lookup"),
            None
        );
    });
}

#[test]
fn proposal_apply_binding_approval_writes_adapter_config_and_binding_row() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P17N").await;
        let boss = make_agent(&store, company.id, "Boss").await;
        let worker = make_agent(&store, company.id, "Worker").await;
        let worker_two = make_agent(&store, company.id, "Worker two").await;
        set_reports_to(&store, worker.id, Some(boss.id)).await;
        set_reports_to(&store, worker_two.id, Some(boss.id)).await;
        let run_id = seed_run(&store, company.id, boss.id).await;
        let secret_one = make_secret(&store, company.id, "apply_one").await;
        let secret_two = make_secret(&store, company.id, "apply_two").await;
        let created = ts("2026-06-01T10:00:00.000Z");
        let far = ts("2999-01-01T00:00:00.000Z");
        let make_binding =
            |target: Uuid, secret_id: Uuid, config_path: &'static str, expires: OffsetDateTime| {
                let store = store.clone();
                async move {
                    store
                        .create_secret_proposal(&new_binding_proposal(
                            company.id,
                            boss.id,
                            target,
                            run_id,
                            Some(secret_id),
                            None,
                            config_path,
                            vec![boss.id],
                            created,
                            expires,
                        ))
                        .await
                        .expect("binding proposal")
                }
            };
        // Env happy path: adapter ref + binding row + approved.
        let env_binding = make_binding(worker.id, secret_one, "env.API_KEY", far).await;
        let applied = store
            .apply_secret_binding_approval(company.id, env_binding.id, secret_one, "user-1")
            .await
            .expect("apply env binding");
        assert_eq!(applied.status, "approved");
        assert_eq!(
            applied.applied_binding_config_path.as_deref(),
            Some("env.API_KEY")
        );
        assert_eq!(applied.value_ciphertext, None);
        assert!(applied.ciphertext_scrubbed_at.is_some());
        let worker_now = store.get_agent(worker.id).await.expect("worker");
        assert_eq!(
            worker_now.adapter_config["env"]["API_KEY"],
            json!({
                "type": "secret_ref",
                "secretId": secret_one.to_string(),
                "version": "latest",
            })
        );
        let bindings = store
            .list_agent_secret_bindings(company.id, worker.id)
            .await
            .expect("worker bindings");
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0]["configPath"], json!("env.API_KEY"));
        assert_eq!(bindings[0]["secretId"], json!(secret_one.to_string()));
        // Re-applying the approved proposal conflicts.
        let reapply = store
            .apply_secret_binding_approval(company.id, env_binding.id, secret_one, "user-1")
            .await
            .expect_err("re-apply approved binding");
        assert!(
            matches!(reapply, StoreError::Conflict(ref message) if message.contains("Only pending proposals can be resolved")),
            "{reapply:?}"
        );
        // Access happy path: top-level adapter key.
        let access_binding = make_binding(worker_two.id, secret_two, "access.GITHUB", far).await;
        store
            .apply_secret_binding_approval(company.id, access_binding.id, secret_two, "user-1")
            .await
            .expect("apply access binding");
        let worker_two_now = store.get_agent(worker_two.id).await.expect("worker two");
        assert_eq!(
            worker_two_now.adapter_config["access.GITHUB"],
            json!({
                "type": "secret_ref",
                "secretId": secret_two.to_string(),
                "version": "latest",
            })
        );
        // Adapter conflict (different secret at the same env
        // path): Conflict and NO mutation anywhere.
        let conflict_binding = make_binding(worker.id, secret_two, "env.API_KEY", far).await;
        let conflict = store
            .apply_secret_binding_approval(company.id, conflict_binding.id, secret_two, "user-1")
            .await
            .expect_err("adapter conflict");
        assert!(
            matches!(conflict, StoreError::Conflict(ref message) if message == "Agent config path already exists: env.API_KEY"),
            "{conflict:?}"
        );
        assert_eq!(
            store
                .get_secret_proposal(company.id, conflict_binding.id)
                .await
                .expect("get conflict binding")
                .expect("conflict binding present")
                .status,
            "pending"
        );
        let worker_after = store
            .get_agent(worker.id)
            .await
            .expect("worker after conflict");
        assert_eq!(
            worker_after.adapter_config["env"]["API_KEY"]["secretId"],
            json!(secret_one.to_string())
        );
        assert_eq!(
            store
                .list_agent_secret_bindings(company.id, worker.id)
                .await
                .expect("bindings after conflict")
                .len(),
            1
        );
        // Identical ref + existing same-secret binding: reuse.
        let identical = make_binding(worker.id, secret_one, "env.API_KEY", far).await;
        store
            .apply_secret_binding_approval(company.id, identical.id, secret_one, "user-1")
            .await
            .expect("apply identical binding");
        assert_eq!(
            store
                .list_agent_secret_bindings(company.id, worker.id)
                .await
                .expect("bindings after identical")
                .len(),
            1
        );
        // Blank-plain slot: overwritten by the secret ref.
        let mut preset = store
            .get_agent(worker.id)
            .await
            .expect("worker preset source")
            .adapter_config;
        preset["env"]["NEW_BLANK"] = json!({ "type": "plain", "value": "" });
        sqlx::query("UPDATE agents SET adapter_config = ? WHERE id = ?")
            .bind(preset.to_string())
            .bind(worker.id.to_string())
            .execute(store.pool())
            .await
            .expect("preset blank plain");
        let blank = make_binding(worker.id, secret_one, "env.NEW_BLANK", far).await;
        store
            .apply_secret_binding_approval(company.id, blank.id, secret_one, "user-1")
            .await
            .expect("apply over blank plain");
        let worker_blank = store
            .get_agent(worker.id)
            .await
            .expect("worker after blank");
        assert_eq!(
            worker_blank.adapter_config["env"]["NEW_BLANK"]["secretId"],
            json!(secret_one.to_string())
        );
        assert_eq!(
            store
                .list_agent_secret_bindings(company.id, worker.id)
                .await
                .expect("bindings after blank")
                .len(),
            2
        );
        // Org reparent breaks the snapshot: Conflict, no
        // mutation.
        let snapshot_binding = make_binding(worker_two.id, secret_two, "env.OTHER", far).await;
        set_reports_to(&store, worker_two.id, None).await;
        let stale = store
            .apply_secret_binding_approval(company.id, snapshot_binding.id, secret_two, "user-1")
            .await
            .expect_err("stale snapshot apply");
        assert!(
            matches!(stale, StoreError::Conflict(ref message) if message.contains("no longer allowed")),
            "{stale:?}"
        );
        assert_eq!(
            store
                .get_secret_proposal(company.id, snapshot_binding.id)
                .await
                .expect("get stale binding")
                .expect("stale binding present")
                .status,
            "pending"
        );
        assert!(
            store
                .get_agent(worker_two.id)
                .await
                .expect("worker two after stale")
                .adapter_config["env"]["OTHER"]
                .is_null()
        );
        // Expired proposal: Conflict, still pending.
        let expired_binding = make_binding(
            worker.id,
            secret_one,
            "env.EXPIRED",
            ts("2026-06-15T10:00:00.000Z"),
        )
        .await;
        let expired = store
            .apply_secret_binding_approval(company.id, expired_binding.id, secret_one, "user-1")
            .await
            .expect_err("expired apply");
        assert!(
            matches!(expired, StoreError::Conflict(ref message) if message == "Expired proposals cannot be approved"),
            "{expired:?}"
        );
        assert_eq!(
            store
                .get_secret_proposal(company.id, expired_binding.id)
                .await
                .expect("get expired binding")
                .expect("expired binding present")
                .status,
            "pending"
        );
    });
}

fn approval_secret(company_id: Uuid, name: &str) -> NewSecret {
    NewSecret {
        company_id,
        name: name.to_owned(),
        key: Some("api_key".to_owned()),
        scope: "company".to_owned(),
        ciphertext: "ciphertext-value".to_owned(),
        created_by_user_id: Some("user-1".to_owned()),
        provider: Some("local_encrypted".to_owned()),
        description: Some("desc".to_owned()),
        external_ref: None,
        provider_config_id: None,
        owner_user_id: None,
        user_secret_definition_id: None,
        owner_agent_id: None,
        owner_project_id: None,
        owner_plugin_id: None,
        value_sha256: "fake-value-sha256".to_owned(),
        fingerprint_sha256: "fake-fingerprint".to_owned(),
    }
}

async fn secret_count_named(store: &Store, name: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM company_secrets WHERE name = ? AND scope = 'company'",
    )
    .bind(name)
    .fetch_one(store.pool())
    .await
    .expect("secret count")
}

#[test]
fn proposal_apply_secret_approval_creates_secret_and_approves() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P17O").await;
        let boss = make_agent(&store, company.id, "Boss").await;
        let run_id = seed_run(&store, company.id, boss.id).await;
        let proposal = store
            .create_secret_proposal(&new_secret_proposal(
                company.id,
                boss.id,
                run_id,
                ts("2026-06-01T10:00:00.000Z"),
                ts("2999-01-01T00:00:00.000Z"),
            ))
            .await
            .expect("secret proposal");
        let (secret, approved) = store
            .apply_secret_proposal_approval(
                company.id,
                proposal.id,
                "user-1",
                approval_secret(company.id, "acme/api_key"),
            )
            .await
            .expect("apply secret approval");
        assert_eq!(secret.name, "acme/api_key");
        assert_eq!(secret.key, "api_key");
        assert_eq!(secret.scope, "company");
        assert_eq!(approved.status, "approved");
        assert_eq!(approved.created_secret_id, Some(secret.id));
        assert_eq!(approved.value_ciphertext, None);
        assert!(approved.ciphertext_scrubbed_at.is_some());
        assert_eq!(secret_count_named(&store, "acme/api_key").await, 1);
        // Replay: CAS now loses, still exactly one secret.
        let again = store
            .apply_secret_proposal_approval(
                company.id,
                proposal.id,
                "user-1",
                approval_secret(company.id, "acme/api_key"),
            )
            .await
            .expect_err("double apply");
        assert!(
            matches!(again, StoreError::Conflict(ref message) if message == "Proposal is no longer pending"),
            "{again:?}"
        );
        assert_eq!(secret_count_named(&store, "acme/api_key").await, 1);
    });
}

#[test]
fn proposal_apply_secret_approval_rolls_back_on_race_expiry_and_duplicate() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P17P").await;
        let boss = make_agent(&store, company.id, "Boss").await;
        let run_id = seed_run(&store, company.id, boss.id).await;
        let far = ts("2999-01-01T00:00:00.000Z");
        let created = ts("2026-06-01T10:00:00.000Z");

        // Lost race: proposal rejected first -> Conflict and
        // NO secret minted (the Y17-4 orphan window closed).
        let raced = store
            .create_secret_proposal(&new_secret_proposal(
                company.id, boss.id, run_id, created, far,
            ))
            .await
            .expect("raced proposal");
        store
            .transition_secret_proposal(
                company.id,
                raced.id,
                "rejected",
                Some("user-2"),
                Some("no"),
            )
            .await
            .expect("reject raced");
        let lost = store
            .apply_secret_proposal_approval(
                company.id,
                raced.id,
                "user-1",
                approval_secret(company.id, "acme/api_key"),
            )
            .await
            .expect_err("apply on rejected");
        assert!(
            matches!(lost, StoreError::Conflict(ref message) if message == "Proposal is no longer pending"),
            "{lost:?}"
        );
        assert_eq!(secret_count_named(&store, "acme/api_key").await, 0);

        // Expired pending -> Conflict, no secret, still pending.
        let expired = store
            .create_secret_proposal(&new_secret_proposal(
                company.id,
                boss.id,
                run_id,
                created,
                ts("2026-01-01T00:00:00.000Z"),
            ))
            .await
            .expect("expired proposal");
        let stale = store
            .apply_secret_proposal_approval(
                company.id,
                expired.id,
                "user-1",
                approval_secret(company.id, "acme/api_key"),
            )
            .await
            .expect_err("apply on expired");
        assert!(
            matches!(stale, StoreError::Conflict(ref message) if message == "Expired proposals cannot be approved"),
            "{stale:?}"
        );
        assert_eq!(secret_count_named(&store, "acme/api_key").await, 0);
        assert_eq!(
            store
                .get_secret_proposal(company.id, expired.id)
                .await
                .expect("get expired")
                .expect("expired present")
                .status,
            "pending"
        );

        // Duplicate name: insert conflict rolls back the CAS
        // too — proposal stays pending, no second secret.
        make_secret(&store, company.id, "acme/api_key").await;
        let dup = store
            .create_secret_proposal(&new_secret_proposal(
                company.id, boss.id, run_id, created, far,
            ))
            .await
            .expect("dup proposal");
        let clash = store
            .apply_secret_proposal_approval(
                company.id,
                dup.id,
                "user-1",
                approval_secret(company.id, "acme/api_key"),
            )
            .await
            .expect_err("apply duplicate name");
        assert!(matches!(clash, StoreError::Conflict(_)), "{clash:?}");
        assert_eq!(
            store
                .get_secret_proposal(company.id, dup.id)
                .await
                .expect("get dup")
                .expect("dup present")
                .status,
            "pending"
        );
        assert_eq!(secret_count_named(&store, "acme/api_key").await, 1);

        // Missing proposal -> NotFound, nothing minted.
        let missing = store
            .apply_secret_proposal_approval(
                company.id,
                Uuid::now_v7(),
                "user-1",
                approval_secret(company.id, "acme/other"),
            )
            .await
            .expect_err("apply missing");
        assert!(matches!(missing, StoreError::NotFound(_)), "{missing:?}");
        assert_eq!(secret_count_named(&store, "acme/other").await, 0);
    });
}
