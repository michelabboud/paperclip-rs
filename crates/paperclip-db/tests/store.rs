//! Store integration tests against in-memory SQLite.
//!
//! Each test gets a fresh `Store::connect_memory()` database, so tests are
//! independent and may reuse prefixes, idempotency keys, and identifiers.
//! Happy paths and failure paths (Conflict / NotFound) are pinned together:
//! the Conflict-vs-NotFound distinction is part of the store contract.
//!
//! Runtime note: `paperclip-db` has no `tokio` dependency (normal or dev),
//! so `#[tokio::test]` cannot compile in this crate today. Tests run on
//! `sqlx::test_block_on`, which is public in sqlx 0.9 and builds a real
//! Tokio current-thread runtime. To switch to `#[tokio::test]`, add
//! `[dev-dependencies] tokio = { workspace = true }` to
//! `crates/paperclip-db/Cargo.toml`, change `run(f)` below to a macro-free
//! `#[tokio::test] async fn`, and drop the `run(...)` wrapper.

use std::future::Future;

use paperclip_db::budgets::{Answer, BudgetChange, MONTHLY, Scope};
use paperclip_db::{NewIssue, Store, StoreError};
use paperclip_domain::{
    AdapterType, Agent, AgentRole, AgentStatus, ApprovalStatus, ApprovalType, Company, CostEvent,
    CostStatus, HeartbeatRunStatus, Issue, IssuePriority, now,
};
use serde_json::{Value, json};
use uuid::Uuid;

/// Drive one async scenario to completion on a real Tokio runtime.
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

fn new_issue(
    title: &str,
    assignee_agent_id: Option<Uuid>,
    assignee_user_id: Option<&str>,
) -> NewIssue {
    NewIssue {
        project_id: None,
        goal_id: None,
        parent_id: None,
        title: title.to_owned(),
        description: None,
        priority: IssuePriority::Medium,
        assignee_agent_id,
        assignee_user_id: assignee_user_id.map(str::to_owned),
        blocked_by_issue_ids: vec![],
    }
}

async fn make_issue(store: &Store, company_id: Uuid, title: &str, agent: Option<Uuid>) -> Issue {
    store
        .create_issue(company_id, new_issue(title, agent, None))
        .await
        .expect("create issue")
}

// -- (1) companies ----------------------------------------------------------

#[test]
fn company_create_duplicate_prefix_conflicts_and_missing_is_not_found() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "PAP").await;
        assert_eq!(company.issue_prefix, "PAP");

        // Round-trip: the stored company reads back identical.
        let fetched = store.get_company(company.id).await.expect("get company");
        assert_eq!(fetched, company);

        // Duplicate issue_prefix is a uniqueness Conflict, never a raw
        // database error leaking SQL/driver text to callers.
        let err = store
            .create_company("Copycat", "PAP")
            .await
            .expect_err("duplicate prefix must fail");
        assert!(
            matches!(err, StoreError::Conflict(_)),
            "duplicate prefix: {err:?}"
        );

        // Missing company is NotFound.
        let missing = Uuid::now_v7();
        let err = store
            .get_company(missing)
            .await
            .expect_err("missing company must fail");
        assert!(matches!(err, StoreError::NotFound(_)), "missing: {err:?}");
    });
}

// -- (2) issue-number allocation --------------------------------------------

#[test]
fn allocate_issue_number_is_monotonic_and_independent_per_company() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let a = make_company(&store, "AAA").await;
        let b = make_company(&store, "BBB").await;

        // Interleaved allocations: each company counts 1, 2, 3 on its own.
        assert_eq!(store.allocate_issue_number(a.id).await.expect("a1"), 1);
        assert_eq!(store.allocate_issue_number(b.id).await.expect("b1"), 1);
        assert_eq!(store.allocate_issue_number(a.id).await.expect("a2"), 2);
        assert_eq!(store.allocate_issue_number(b.id).await.expect("b2"), 2);
        assert_eq!(store.allocate_issue_number(a.id).await.expect("a3"), 3);
        assert_eq!(store.allocate_issue_number(b.id).await.expect("b3"), 3);

        // The counter on the company row reflects the allocations.
        assert_eq!(
            store.get_company(a.id).await.expect("get a").issue_counter,
            3
        );

        // Allocating for a missing company is NotFound, not a silent 0.
        let err = store
            .allocate_issue_number(Uuid::now_v7())
            .await
            .expect_err("missing company must fail");
        assert!(matches!(err, StoreError::NotFound(_)), "missing: {err:?}");
    });
}

// -- (3) issue creation -------------------------------------------------------

#[test]
fn create_issue_assigns_sequential_identifiers_and_rejects_two_assignees() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "PAP").await;
        let agent = make_agent(&store, company.id, "Worker").await;

        let first = make_issue(&store, company.id, "First", Some(agent.id)).await;
        assert_eq!(first.identifier.as_deref(), Some("PAP-1"));
        assert_eq!(first.issue_number, Some(1));

        let second = make_issue(&store, company.id, "Second", None).await;
        assert_eq!(second.identifier.as_deref(), Some("PAP-2"));
        assert_eq!(second.issue_number, Some(2));

        // Resolution by human identifier returns the same row.
        let by_ref = store
            .get_issue_by_ref("PAP-1")
            .await
            .expect("get by identifier");
        assert_eq!(by_ref.id, first.id);
        // Resolution by UUID string works too.
        let by_uuid = store
            .get_issue_by_ref(&second.id.to_string())
            .await
            .expect("get by uuid");
        assert_eq!(by_uuid.id, second.id);
        // Unknown identifier is NotFound.
        let err = store
            .get_issue_by_ref("PAP-99")
            .await
            .expect_err("unknown identifier must fail");
        assert!(matches!(err, StoreError::NotFound(_)), "unknown: {err:?}");

        // Listing shows both issues created so far.
        let listed = store
            .list_issues(company.id, None, None)
            .await
            .expect("list issues");
        assert_eq!(listed.len(), 2);

        // Both assignees set at once is a Conflict (single-assignee rule),
        // enforced before any identifier is burned on the happy path.
        let err = store
            .create_issue(
                company.id,
                new_issue("Too many owners", Some(agent.id), Some("user-9")),
            )
            .await
            .expect_err("two assignees must fail");
        assert!(matches!(err, StoreError::Conflict(_)), "both: {err:?}");

        // Creating under a missing company is NotFound.
        let err = store
            .create_issue(Uuid::now_v7(), new_issue("Orphan", None, None))
            .await
            .expect_err("missing company must fail");
        assert!(matches!(err, StoreError::NotFound(_)), "missing: {err:?}");
    });
}

// -- (4) atomic checkout ------------------------------------------------------

#[test]
fn checkout_cas_blocks_second_and_wrong_agent_and_release_is_holder_scoped() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "PAP").await;
        let holder = make_agent(&store, company.id, "Holder").await;
        let other = make_agent(&store, company.id, "Bystander").await;
        let issue = make_issue(&store, company.id, "Claim me", Some(holder.id)).await;

        // Real runs: checkout requires a live run row for this
        // company+agent (review ruling H6 — fabricated ids rejected).
        let queued1 = store
            .enqueue_wakeup(
                company.id,
                holder.id,
                Some(issue.id),
                "manual",
                None,
                &serde_json::json!({}),
                None,
                None,
                None,
            )
            .await
            .expect("enqueue run1");
        let run1 = store
            .claim_next_run(holder.id)
            .await
            .expect("claim run1")
            .expect("a queued run exists")
            .id;
        assert_eq!(queued1.id, run1);
        let run2 = store
            .enqueue_wakeup(
                company.id,
                holder.id,
                Some(issue.id),
                "manual",
                None,
                &serde_json::json!({}),
                None,
                None,
                None,
            )
            .await
            .expect("enqueue run2")
            .id;
        let stranger_run = Uuid::now_v7();

        // Happy path: the assignee checks out; both lock fields name the run.
        let checked = store
            .checkout_issue(issue.id, holder.id, run1)
            .await
            .expect("first checkout");
        assert_eq!(checked.checkout_run_id, Some(run1));
        assert_eq!(checked.execution_run_id, Some(run1));

        // Second checkout by the same agent for the same run conflicts:
        // the issue is already locked, even for its legitimate holder.
        let err = store
            .checkout_issue(issue.id, holder.id, run1)
            .await
            .expect_err("double checkout must fail");
        assert!(matches!(err, StoreError::Conflict(_)), "double: {err:?}");

        // A different run for the holder also conflicts while locked.
        let err = store
            .checkout_issue(issue.id, holder.id, run2)
            .await
            .expect_err("second run must fail");
        assert!(matches!(err, StoreError::Conflict(_)), "run2: {err:?}");

        // The wrong agent can never check out, locked or not.
        let err = store
            .checkout_issue(issue.id, other.id, stranger_run)
            .await
            .expect_err("wrong agent must fail");
        assert!(matches!(err, StoreError::Conflict(_)), "wrong: {err:?}");

        // Release by a non-holder is a Conflict (issue not locked by this
        // run): the lock must survive, so a re-checkout attempt conflicts.
        let err = store
            .release_issue(issue.id, stranger_run)
            .await
            .expect_err("release by stranger must fail");
        assert!(matches!(err, StoreError::Conflict(_)), "stranger: {err:?}");
        let still_locked = store.get_issue(issue.id).await.expect("get issue");
        assert_eq!(still_locked.checkout_run_id, Some(run1));
        let err = store
            .checkout_issue(issue.id, holder.id, run2)
            .await
            .expect_err("issue must still be locked");
        assert!(matches!(err, StoreError::Conflict(_)), "still: {err:?}");

        // Release by the holder unlocks; the next checkout succeeds.
        store
            .release_issue(issue.id, run1)
            .await
            .expect("holder release");
        let rechecked = store
            .checkout_issue(issue.id, holder.id, run2)
            .await
            .expect("checkout after holder release");
        assert_eq!(rechecked.checkout_run_id, Some(run2));

        // After releasing again, the wrong agent still conflicts while the
        // rightful assignee succeeds.
        store
            .release_issue(issue.id, run2)
            .await
            .expect("second release");
        let err = store
            .checkout_issue(issue.id, other.id, stranger_run)
            .await
            .expect_err("wrong agent after release must fail");
        assert!(matches!(err, StoreError::Conflict(_)), "wrong2: {err:?}");
        store
            .checkout_issue(issue.id, holder.id, run1)
            .await
            .expect("holder checkout after release");
    });
}

// -- (5) comments -------------------------------------------------------------

#[test]
fn comments_list_in_creation_order_and_client_request_id_is_scoped_per_author() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "PAP").await;
        let alice = make_agent(&store, company.id, "Alice").await;
        let bob = make_agent(&store, company.id, "Bob").await;
        let issue = make_issue(&store, company.id, "Discuss", None).await;

        let first = store
            .create_comment(
                company.id,
                issue.id,
                Some(alice.id),
                None,
                None,
                "first",
                Some("req-1"),
                None,
            )
            .await
            .expect("first comment");
        let second = store
            .create_comment(
                company.id,
                issue.id,
                Some(alice.id),
                None,
                None,
                "second",
                Some("req-2"),
                None,
            )
            .await
            .expect("second comment");

        // Listing is in creation order with bodies intact.
        let listed = store.list_comments(issue.id).await.expect("list comments");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["body"].as_str(), Some("first"));
        assert_eq!(listed[1]["body"].as_str(), Some("second"));
        assert_eq!(listed[0]["id"].as_str(), Some(first.to_string().as_str()));
        assert_eq!(listed[1]["id"].as_str(), Some(second.to_string().as_str()));

        // Same author + same client_request_id is a Conflict (retry-safe
        // comment creation must not double-post).
        let err = store
            .create_comment(
                company.id,
                issue.id,
                Some(alice.id),
                None,
                None,
                "duplicate retry",
                Some("req-1"),
                None,
            )
            .await
            .expect_err("duplicate client_request_id must fail");
        assert!(matches!(err, StoreError::Conflict(_)), "dup: {err:?}");

        // A different author may reuse the same client_request_id.
        let bobs = store
            .create_comment(
                company.id,
                issue.id,
                Some(bob.id),
                None,
                None,
                "bob reuses req-1",
                Some("req-1"),
                None,
            )
            .await
            .expect("other author same key");
        assert_ne!(bobs, first);

        // Comments without a client_request_id never collide.
        store
            .create_comment(
                company.id,
                issue.id,
                Some(alice.id),
                None,
                None,
                "no key a",
                None,
                None,
            )
            .await
            .expect("no-key comment a");
        store
            .create_comment(
                company.id,
                issue.id,
                Some(alice.id),
                None,
                None,
                "no key b",
                None,
                None,
            )
            .await
            .expect("no-key comment b");

        let listed = store.list_comments(issue.id).await.expect("list again");
        assert_eq!(listed.len(), 5);
        assert_eq!(listed[2]["body"].as_str(), Some("bob reuses req-1"));
    });
}

// -- (6) approvals --------------------------------------------------------------

#[test]
fn approvals_decide_once_then_conflict_and_missing_is_not_found() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "PAP").await;
        let requester = make_agent(&store, company.id, "Ceo").await;

        let approval = store
            .create_approval(
                company.id,
                ApprovalType::HireAgent,
                Some(requester.id),
                None,
                &json!({"agentName": "New Hire"}),
            )
            .await
            .expect("create approval");
        assert_eq!(approval.status, ApprovalStatus::Pending);
        assert_eq!(approval.approval_type, ApprovalType::HireAgent);

        // First decision wins and records who/when.
        let decided = store
            .decide_approval(
                approval.id,
                ApprovalStatus::Approved,
                "user-1",
                Some("ship it"),
            )
            .await
            .expect("decide approval");
        assert_eq!(decided.status, ApprovalStatus::Approved);
        assert_eq!(decided.decided_by_user_id.as_deref(), Some("user-1"));
        assert!(decided.decided_at.is_some());

        // Second decision on a settled approval is a Conflict (CAS).
        let err = store
            .decide_approval(approval.id, ApprovalStatus::Rejected, "user-2", None)
            .await
            .expect_err("second decide must fail");
        assert!(matches!(err, StoreError::Conflict(_)), "second: {err:?}");

        // The stored decision is unchanged by the failed second decide.
        let reread = store.get_approval(approval.id).await.expect("reread");
        assert_eq!(reread.status, ApprovalStatus::Approved);

        // Deciding a missing approval is NotFound, distinct from Conflict.
        let err = store
            .decide_approval(Uuid::now_v7(), ApprovalStatus::Approved, "user-1", None)
            .await
            .expect_err("missing decide must fail");
        assert!(matches!(err, StoreError::NotFound(_)), "missing: {err:?}");
    });
}

// -- (7) wakeups, runs ----------------------------------------------------------

#[test]
fn wakeup_enqueue_is_idempotent_claim_runs_and_settle_succeeds() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "PAP").await;
        let agent = make_agent(&store, company.id, "Runner").await;

        let enqueued = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                None,
                "manual",
                None,
                &json!({}),
                Some("wake-1"),
                Some("user"),
                Some("user-1"),
            )
            .await
            .expect("enqueue wakeup");
        assert_eq!(enqueued.status, HeartbeatRunStatus::Queued);
        assert_eq!(enqueued.agent_id, agent.id);

        // Replaying the same idempotency key returns the SAME run and
        // does not enqueue a duplicate.
        let replay = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                None,
                "manual",
                None,
                &json!({}),
                Some("wake-1"),
                Some("user"),
                Some("user-1"),
            )
            .await
            .expect("replay wakeup");
        assert_eq!(replay.id, enqueued.id);
        let runs = store.list_runs(company.id, 10).await.expect("list runs");
        assert_eq!(runs.len(), 1);

        // Claim moves the queued run to running; a second claim finds none.
        let claimed = store
            .claim_next_run(agent.id)
            .await
            .expect("claim run")
            .expect("a run must be claimable");
        assert_eq!(claimed.id, enqueued.id);
        assert_eq!(claimed.status, HeartbeatRunStatus::Running);
        let none = store.claim_next_run(agent.id).await.expect("claim again");
        assert!(none.is_none(), "no second queued run: {none:?}");

        // Settling as succeeded is visible through get_run and list_runs.
        let settled = store
            .settle_run(
                enqueued.id,
                HeartbeatRunStatus::Succeeded,
                Some(0),
                None,
                None,
                None,
                Some(&json!({"ok": true})),
                None,
                None,
                None,
            )
            .await
            .expect("settle run");
        assert_eq!(settled.status, HeartbeatRunStatus::Succeeded);
        let runs = store.list_runs(company.id, 10).await.expect("list settled");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, HeartbeatRunStatus::Succeeded);

        // Replay lookup is by idempotency key alone (no status filter,
        // latest wins): after settle, the same key replays the settled
        // run itself instead of enqueueing a fresh one.
        let replay_settled = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                None,
                "manual",
                None,
                &json!({}),
                Some("wake-1"),
                Some("user"),
                Some("user-1"),
            )
            .await
            .expect("replay after settle");
        assert_eq!(replay_settled.id, enqueued.id);
        assert_eq!(replay_settled.status, HeartbeatRunStatus::Succeeded);
    });
}

// -- (8) costs ------------------------------------------------------------------

#[test]
fn costs_are_idempotent_by_key_and_counted_once() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "PAP").await;
        let agent = make_agent(&store, company.id, "Spender").await;

        const AMOUNT: i64 = 2_500_000_000;
        let event_id = Uuid::now_v7();
        let event = CostEvent {
            id: event_id,
            company_id: company.id,
            agent_id: Some(agent.id),
            issue_id: None,
            heartbeat_run_id: None,
            project_id: None,
            idempotency_key: Some("k1".to_owned()),
            status: CostStatus::Reported,
            amount_sub_cents: AMOUNT,
            provider: Some("test-provider".to_owned()),
            model: Some("test-model".to_owned()),
            biller: None,
            billing_type: None,
            goal_id: None,
            responsible_user_id: None,
            input_tokens: 0,
            cached_input_tokens: 0,
            output_tokens: 0,
            occurred_at: now(),
            created_at: now(),
        };

        // First record returns the event id; an exact replay returns the
        // same id without inserting a second row.
        let first = store.record_cost(&event).await.expect("record cost");
        assert_eq!(first, event_id);
        let replay = store.record_cost(&event).await.expect("replay cost");
        assert_eq!(replay, event_id);

        // A replay carrying a different event id but the same key still
        // resolves to the first row, so retries cannot double-charge.
        let retry = CostEvent {
            id: Uuid::now_v7(),
            ..event.clone()
        };
        let retry_id = store.record_cost(&retry).await.expect("retry cost");
        assert_eq!(retry_id, event_id);

        // Summary counts the charge exactly once.
        let summary = store
            .cost_summary(company.id, (None, None))
            .await
            .expect("cost summary");
        assert_eq!(summary["totalAmountSubCents"], json!(AMOUNT));

        // The charge occurred now, so it is inside this month's spend.
        let spent = store.spent_this_month(company.id).await.expect("spent");
        assert!(spent >= AMOUNT, "spent {spent} must cover {AMOUNT}");
    });
}

// -- (9) agent API keys ---------------------------------------------------------

#[test]
fn issue_assignee_update_masks_missing_and_out_of_company_references() {
    run(async {
        let store = Store::connect_memory().await.unwrap();
        let company = make_company(&store, "REF").await;
        let neighbor = make_company(&store, "ALT").await;
        let outside_agent = make_agent(&store, neighbor.id, "Other").await;
        let issue = make_issue(&store, company.id, "Fixture issue", None).await;
        let mut denials = Vec::new();
        for agent_id in [outside_agent.id, Uuid::new_v4()] {
            let err = store
                .update_issue(
                    issue.id,
                    paperclip_db::IssueUpdate {
                        assignee_agent_id: Some(Some(agent_id)),
                        ..Default::default()
                    },
                )
                .await
                .unwrap_err();
            assert!(matches!(err, StoreError::Conflict(_)), "{err}");
            denials.push(err.to_string());
        }
        assert_eq!(denials[0], denials[1]);
        assert_eq!(
            store.get_issue(issue.id).await.unwrap().assignee_agent_id,
            None
        );
    });
}

#[test]
fn approval_transitions_respect_company_and_lifecycle_state() {
    run(async {
        let store = Store::connect_memory().await.unwrap();
        let company = make_company(&store, "APR").await;
        let neighbor = make_company(&store, "NEI").await;
        let agent = make_agent(&store, company.id, "Engineer").await;
        store
            .pause_agent_for_budget(company.id, agent.id)
            .await
            .unwrap();

        store
            .resume_budget_paused_agent(neighbor.id, agent.id)
            .await
            .unwrap();
        assert_eq!(
            store.get_agent(agent.id).await.unwrap().status,
            AgentStatus::Paused
        );
        store
            .resume_budget_paused_agent(company.id, agent.id)
            .await
            .unwrap();
        assert_eq!(
            store.get_agent(agent.id).await.unwrap().status,
            AgentStatus::Idle
        );

        for status in [
            AgentStatus::Paused,
            AgentStatus::PendingApproval,
            AgentStatus::Terminated,
        ] {
            store.set_agent_status(agent.id, status).await.unwrap();
            store
                .resume_budget_paused_agent(company.id, agent.id)
                .await
                .unwrap();
            assert_eq!(store.get_agent(agent.id).await.unwrap().status, status);
        }

        store
            .set_agent_status(agent.id, AgentStatus::PendingApproval)
            .await
            .unwrap();
        store
            .apply_hire_approval(neighbor.id, agent.id, true)
            .await
            .unwrap();
        assert_eq!(
            store.get_agent(agent.id).await.unwrap().status,
            AgentStatus::PendingApproval
        );
        store
            .apply_hire_approval(company.id, agent.id, true)
            .await
            .unwrap();
        assert_eq!(
            store.get_agent(agent.id).await.unwrap().status,
            AgentStatus::Idle
        );
        store
            .apply_hire_approval(neighbor.id, agent.id, false)
            .await
            .unwrap();
        assert_eq!(
            store.get_agent(agent.id).await.unwrap().status,
            AgentStatus::Idle
        );
    });
}

#[test]
fn agent_keys_lookup_by_hash_and_revoke_hides_key() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "PAP").await;
        let agent = make_agent(&store, company.id, "Keyed").await;

        let key_id = store
            .insert_agent_key(agent.id, company.id, "deploy", "hash-abc-123", "user-1")
            .await
            .expect("insert key");

        // Live hash resolves to (agent, company, responsible user).
        let found = store
            .agent_by_key_hash("hash-abc-123")
            .await
            .expect("lookup key")
            .expect("key must resolve");
        assert_eq!(found.0, agent.id);
        assert_eq!(found.1, company.id);
        assert_eq!(found.2, "user-1");

        // Unknown hash resolves to None, not an error.
        let missing = store
            .agent_by_key_hash("hash-nope")
            .await
            .expect("lookup unknown");
        assert!(missing.is_none());

        // After revocation the same hash no longer resolves.
        store.revoke_agent_key(key_id).await.expect("revoke key");
        let revoked = store
            .agent_by_key_hash("hash-abc-123")
            .await
            .expect("lookup revoked");
        assert!(
            revoked.is_none(),
            "revoked key must not resolve: {revoked:?}"
        );
    });
}

// -- (10) run events --------------------------------------------------------------

#[test]
fn run_events_get_monotonic_seq_and_list_in_order() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "PAP").await;
        let agent = make_agent(&store, company.id, "Logger").await;
        let run_row = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                None,
                "manual",
                None,
                &json!({}),
                None,
                None,
                None,
            )
            .await
            .expect("enqueue run for events");

        let seq1 = store
            .append_run_event(
                run_row.id,
                "log",
                Some("stdout"),
                Some("info"),
                Some("one"),
                None,
            )
            .await
            .expect("append one");
        let seq2 = store
            .append_run_event(
                run_row.id,
                "log",
                Some("stdout"),
                Some("info"),
                Some("two"),
                Some(&json!({"n": 2})),
            )
            .await
            .expect("append two");
        let seq3 = store
            .append_run_event(
                run_row.id,
                "log",
                Some("stderr"),
                Some("warn"),
                Some("three"),
                None,
            )
            .await
            .expect("append three");
        assert_eq!((seq1, seq2, seq3), (1, 2, 3));

        // Listing returns seq 1, 2, 3 in order with payloads intact.
        let events = store
            .list_run_events(run_row.id)
            .await
            .expect("list events");
        assert_eq!(events.len(), 3);
        let seqs: Vec<i64> = events
            .iter()
            .map(|e| e["seq"].as_i64().expect("seq"))
            .collect();
        assert_eq!(seqs, vec![1, 2, 3]);
        assert_eq!(events[0]["message"].as_str(), Some("one"));
        assert_eq!(events[1]["message"].as_str(), Some("two"));
        assert_eq!(events[1]["payload"], json!({"n": 2}));
        assert_eq!(events[2]["message"].as_str(), Some("three"));

        // Appending to a missing run is NotFound.
        let err = store
            .append_run_event(Uuid::now_v7(), "log", None, None, None, None)
            .await
            .expect_err("missing run must fail");
        assert!(matches!(err, StoreError::NotFound(_)), "missing: {err:?}");
    });
}

// -- (11) reap stuck runs -------------------------------------------------------

#[test]
fn reap_stuck_runs_fails_orphaned_running_run_once() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "PAP").await;
        let agent = make_agent(&store, company.id, "Runner").await;
        store
            .enqueue_wakeup(
                company.id,
                agent.id,
                None,
                "manual",
                None,
                &json!({}),
                None,
                None,
                None,
            )
            .await
            .expect("enqueue run");
        let claimed = store
            .claim_next_run(agent.id)
            .await
            .expect("claim run")
            .expect("a queued run exists");
        assert_eq!(claimed.status, HeartbeatRunStatus::Running);

        // A freshly started run is not stuck yet.
        assert_eq!(
            store.reap_stuck_runs(3600).await.expect("reap fresh"),
            0,
            "fresh run must not be reaped"
        );

        // Backdate started_at to simulate a run orphaned by a restart.
        sqlx::query("UPDATE heartbeat_runs SET started_at = ? WHERE id = ?")
            .bind("2000-01-01T00:00:00.000Z")
            .bind(claimed.id.to_string())
            .execute(store.pool())
            .await
            .expect("backdate started_at");

        assert_eq!(
            store.reap_stuck_runs(60).await.expect("reap stuck"),
            1,
            "orphaned run must be reaped exactly once"
        );
        let reaped = store.get_run(claimed.id).await.expect("get reaped run");
        assert_eq!(reaped.status, HeartbeatRunStatus::Failed);
        assert_eq!(
            reaped.error.as_deref(),
            Some("orphaned: server restarted during run")
        );

        // Second sweep finds nothing left to reap.
        assert_eq!(store.reap_stuck_runs(60).await.expect("reap again"), 0);
    });
}

#[test]
fn list_activity_since_pages_forward_from_cursor() {
    run(async {
        let store = Store::connect_memory().await.expect("store");
        let company = make_company(&store, "act").await;
        for action in ["first", "second", "third"] {
            store
                .log_activity(
                    company.id,
                    "user",
                    "user-1",
                    action,
                    "issue",
                    "issue-1",
                    None,
                    None,
                    &json!({}),
                )
                .await
                .expect("log activity");
        }
        let key = |row: &serde_json::Value| {
            (
                row["createdAt"].as_str().expect("createdAt").to_owned(),
                row["id"].as_str().expect("id").to_owned(),
            )
        };
        let all = store
            .list_activity_since(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                None,
                10,
            )
            .await
            .expect("since none")
            .0;
        assert_eq!(all.len(), 3);
        let actions: Vec<&str> = all.iter().map(|r| r["action"].as_str().unwrap()).collect();
        assert_eq!(actions, ["first", "second", "third"]);
        let after_first = key(&all[0]);
        let rest = store
            .list_activity_since(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                Some(&after_first),
                10,
            )
            .await
            .expect("since first")
            .0;
        let rest_actions: Vec<&str> = rest.iter().map(|r| r["action"].as_str().unwrap()).collect();
        assert_eq!(rest_actions, ["second", "third"]);
        let after_last = key(&all[2]);
        let empty = store
            .list_activity_since(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                Some(&after_last),
                10,
            )
            .await
            .expect("since last")
            .0;
        assert!(empty.is_empty());
    });
}

// -- Phase 9 contract (Lane D / L1 DB) ---------------------------------------

fn stamp(t: time::OffsetDateTime) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    t.format(&fmt).expect("canonical stamp")
}

fn base_cost(company_id: Uuid) -> CostEvent {
    CostEvent {
        id: Uuid::now_v7(),
        company_id,
        agent_id: None,
        issue_id: None,
        heartbeat_run_id: None,
        project_id: None,
        idempotency_key: None,
        status: CostStatus::Reported,
        amount_sub_cents: 0,
        provider: None,
        model: None,
        biller: None,
        billing_type: None,
        goal_id: None,
        responsible_user_id: None,
        input_tokens: 0,
        cached_input_tokens: 0,
        output_tokens: 0,
        occurred_at: now(),
        created_at: now(),
    }
}

async fn seed_document(store: &Store, company_id: Uuid, issue_id: Uuid) -> Uuid {
    let id = Uuid::now_v7();
    let stamp = stamp(now());
    sqlx::query(
        "INSERT INTO documents (id, company_id, latest_body, created_at, updated_at) \
         VALUES (?, ?, 'body', ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(&stamp)
    .bind(&stamp)
    .execute(store.pool())
    .await
    .expect("seed document");
    sqlx::query(
        "INSERT INTO issue_documents (id, company_id, issue_id, document_id, key, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'plan', ?, ?)",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(company_id.to_string())
    .bind(issue_id.to_string())
    .bind(id.to_string())
    .bind(&stamp)
    .bind(&stamp)
    .execute(store.pool())
    .await
    .expect("seed issue document");
    id
}

#[test]
fn fresh_migrate_applies_0001_through_0074() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM schema_migrations")
            .fetch_one(store.pool())
            .await
            .expect("migration count");
        // Phase 11 ledger: 0029-0033 added (contract section 3);
        // Phase 12: 0034 chat, 0035 access, 0036 secrets, 0037
        // case annotations (contract section 3 ledger);
        // Phase 13: 0038 provider configs, 0039 user secret
        // definitions, 0040 issue presence, 0041 cli-auth
        // challenges (phase13 contract section 3 ledger);
        // Phase 16: 0042 secret access events (phase16
        // contract section 3 ledger);
        // Phase 17: 0043 company secret proposals (phase17
        // contract section 3 ledger);
        // Phase 18: 0044 issue conversation/trust (phase18
        // contract section 3 ledger);
        // Phase 21: 0045 user secret declarations (phase21
        // contract section 3 ledger);
        // Phase 22: 0046 chat publications (phase22
        // contract section 3 ledger).
        // Phase 23: 0047 chat foundation (phase23
        // contract section 3 ledger);
        // Phase 24: 0048 skill sources (phase24
        // contract section 12-S ledger).
        // Phase 26: 0049 chat endpoint test stamp
        // (phase26 contract E26-5 ledger).
        // Phase 27: 0050 skill provenance (phase27
        // contract E27-5 ledger).
        // Phase 31: 0051 skill source columns (phase31
        // contract E31-6 ledger).
        // Phase 32: 0052 tool connections (phase32
        // contract E32-1 ledger).
        // Phase 34: 0053 project access members
        // (phase34 contract E34-13 ledger).
        // Phase 36: 0054 tool connections widening
        // (phase36 contract E36-1 ledger).
        // Phase 37: 0055 skill source entries
        // (phase37 contract E37-15 ledger).
        // Phase 42: 0056 skill import budgets
        // (phase42 contract E42-2 ledger).
        // Phase 43: 0057 connection grants
        // (phase43 contract E43-1 ledger).
        // Access release: 0058 CLI company intent.
        // Phase 44: 0059 issue tree control.
        // Parity lanes: 0060–0074, latest remote agent profiles.
        assert_eq!(count, 74);
        let latest: String = sqlx::query_scalar(
            "SELECT version FROM schema_migrations ORDER BY version DESC LIMIT 1",
        )
        .fetch_one(store.pool())
        .await
        .expect("latest ledger row");
        assert_eq!(latest, "0074_remote_agent_profiles");
    });
}

#[test]
fn plugin_config_companies_lists_only_that_plugin() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let a = make_company(&store, "PA").await;
        let b = make_company(&store, "PB").await;
        store
            .set_plugin_config("plugin-a", a.id, &json!({ "x": 1 }))
            .await
            .expect("config a");
        store
            .set_plugin_config("plugin-a", b.id, &json!({}))
            .await
            .expect("config b");
        store
            .set_plugin_config("plugin-b", a.id, &json!({}))
            .await
            .expect("config other plugin");
        let listed = store
            .list_plugin_config_companies("plugin-a")
            .await
            .expect("list companies");
        let mut expected = vec![a.id, b.id];
        expected.sort();
        assert_eq!(listed, expected);
        assert_eq!(
            store
                .list_plugin_config_companies("plugin-b")
                .await
                .expect("list b"),
            vec![a.id]
        );
        assert!(
            store
                .list_plugin_config_companies("plugin-absent")
                .await
                .expect("list absent")
                .is_empty()
        );
    });
}

#[test]
fn instance_experimental_merges_and_null_deletes() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let merged = store
            .set_instance_experimental(&json!({ "enableManagedSandboxOnly": true }))
            .await
            .expect("set one");
        assert_eq!(merged, json!({ "enableManagedSandboxOnly": true }));
        let merged = store
            .set_instance_experimental(&json!({ "otherKey": 1 }))
            .await
            .expect("set second");
        assert_eq!(
            merged,
            json!({ "enableManagedSandboxOnly": true, "otherKey": 1 })
        );
        let merged = store
            .set_instance_experimental(&json!({ "enableManagedSandboxOnly": null }))
            .await
            .expect("delete key");
        assert_eq!(merged, json!({ "otherKey": 1 }));
        let settings = store.get_instance_settings().await.expect("settings");
        assert_eq!(settings["experimental"], json!({ "otherKey": 1 }));
        let err = store
            .set_instance_experimental(&json!(["not-an-object"]))
            .await
            .expect_err("non-object patch rejected");
        assert!(matches!(err, StoreError::InvalidData(_, _)), "{err:?}");
    });
}

#[test]
fn webhook_secret_writes_signing_mode_and_delivery_receipt() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "WH").await;
        let routine = store
            .create_routine(
                company.id,
                "Hooked",
                None,
                None,
                None,
                IssuePriority::Medium,
            )
            .await
            .expect("routine");
        let routine_id: Uuid = routine["id"]
            .as_str()
            .expect("routine id")
            .parse()
            .expect("uuid");
        let secret_id = Uuid::now_v7();
        let trigger_id = store
            .create_routine_trigger(
                company.id,
                routine_id,
                "webhook",
                None,
                None,
                None,
                Some("pub-9test"),
            )
            .await
            .expect("trigger");
        store
            .set_routine_trigger_webhook_secret(
                trigger_id,
                Some(secret_id),
                Some(300),
                Some("bearer"),
            )
            .await
            .expect("set secret bearer");
        let trigger = store
            .trigger_by_public_id("pub-9test")
            .await
            .expect("trigger row");
        assert_eq!(trigger["signingMode"], json!("bearer"));
        assert_eq!(trigger["secretId"], json!(secret_id.to_string()));
        assert_eq!(trigger["replayWindowSec"], json!(300));
        store
            .set_routine_trigger_webhook_secret(trigger_id, Some(secret_id), Some(300), None)
            .await
            .expect("clear mode");
        let trigger = store
            .trigger_by_public_id("pub-9test")
            .await
            .expect("trigger row cleared");
        assert_eq!(trigger["signingMode"], Value::Null);
        store
            .set_trigger_last_webhook_delivery(
                trigger_id,
                &json!({
                    "status": "received",
                    "receivedAt": "2026-12-09T00:00:00.000Z",
                    "test": false,
                }),
            )
            .await
            .expect("delivery receipt");
        let trigger = store
            .trigger_by_public_id("pub-9test")
            .await
            .expect("trigger row receipt");
        let stored = trigger["lastWebhookDelivery"]
            .as_str()
            .expect("receipt text");
        assert!(stored.contains("\"received\""), "{stored}");
        let err = store
            .set_trigger_last_webhook_delivery(Uuid::now_v7(), &json!({}))
            .await
            .expect_err("unknown trigger receipt");
        assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");
    });
}

#[test]
fn skill_category_counts_and_ref_resolution() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "SK").await;
        let other = make_company(&store, "SO").await;
        let k1 = store
            .insert_company_skill(company.id, "k1", "One", "md1")
            .await
            .expect("k1");
        let k2 = store
            .insert_company_skill(company.id, "k2", "Two", "md2")
            .await
            .expect("k2");
        store
            .insert_company_skill(company.id, "k3", "Three", "md3")
            .await
            .expect("k3");
        sqlx::query("UPDATE company_skills SET categories_json = ? WHERE id = ?")
            .bind(json!(["b", "a"]).to_string())
            .bind(k1.to_string())
            .execute(store.pool())
            .await
            .expect("categories k1");
        sqlx::query(
            "UPDATE company_skills SET categories_json = ?, slug = 'custom-slug' WHERE id = ?",
        )
        .bind(json!(["a", "a", "c"]).to_string())
        .bind(k2.to_string())
        .execute(store.pool())
        .await
        .expect("categories k2");
        let counts = store
            .skill_category_counts(company.id)
            .await
            .expect("counts");
        assert_eq!(
            counts,
            vec![
                json!({ "slug": "a", "count": 2 }),
                json!({ "slug": "b", "count": 1 }),
                json!({ "slug": "c", "count": 1 }),
            ]
        );
        let by_id = store
            .get_company_skill_by_ref(company.id, &k1.to_string())
            .await
            .expect("by id")
            .expect("row by id");
        assert_eq!(by_id["key"], json!("k1"));
        let by_key = store
            .get_company_skill_by_ref(company.id, "k2")
            .await
            .expect("by key")
            .expect("row by key");
        assert_eq!(by_key["id"], json!(k2.to_string()));
        let by_slug = store
            .get_company_skill_by_ref(company.id, "custom-slug")
            .await
            .expect("by slug")
            .expect("row by slug");
        assert_eq!(by_slug["id"], json!(k2.to_string()));
        assert!(
            store
                .get_company_skill_by_ref(other.id, "k1")
                .await
                .expect("cross company")
                .is_none()
        );
        assert!(
            store
                .get_company_skill_by_ref(company.id, "absent")
                .await
                .expect("absent")
                .is_none()
        );
    });
}

#[test]
fn annotation_thread_comment_reaction_vertical() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "AN").await;
        let other = make_company(&store, "AO").await;
        let agent = make_agent(&store, company.id, "Author").await;
        let issue = make_issue(&store, company.id, "Doc issue", Some(agent.id)).await;
        let document_id = seed_document(&store, company.id, issue.id).await;
        let other_issue = make_issue(&store, other.id, "Other issue", None).await;
        let other_doc = seed_document(&store, other.id, other_issue.id).await;

        let thread = store
            .create_annotation_thread(&json!({
                "companyId": company.id.to_string(),
                "issueId": issue.id.to_string(),
                "documentId": document_id.to_string(),
                "baseRevisionId": Uuid::now_v7().to_string(),
                "baseRevisionNumber": 1,
                "anchorSelector": {
                    "quote": { "exact": "hello", "prefix": "pre", "suffix": "post" },
                    "position": { "normalizedStart": 0, "normalizedEnd": 5 },
                },
                "createdByAgentId": agent.id.to_string(),
            }))
            .await
            .expect("create thread");
        let thread_id: Uuid = thread["id"]
            .as_str()
            .expect("thread id")
            .parse()
            .expect("uuid");
        assert_eq!(thread["quote"], json!("hello"));
        assert_eq!(thread["prefix"], json!("pre"));
        assert_eq!(thread["status"], json!("open"));
        assert_eq!(thread["anchorState"], json!("matched"));

        let cross = store
            .create_annotation_thread(&json!({
                "companyId": company.id.to_string(),
                "issueId": issue.id.to_string(),
                "documentId": other_doc.to_string(),
                "baseRevisionNumber": 1,
            }))
            .await
            .expect_err("cross-company document rejected");
        assert!(matches!(cross, StoreError::Conflict(_)), "{cross:?}");

        let comment = store
            .add_annotation_comment(&json!({
                "companyId": company.id.to_string(),
                "threadId": thread_id.to_string(),
                "body": "first note",
                "authorAgentId": agent.id.to_string(),
                "sourceTrust": { "forged": true },
            }))
            .await
            .expect("add comment");
        let comment_id: Uuid = comment["id"]
            .as_str()
            .expect("comment id")
            .parse()
            .expect("uuid");
        // Phase 11 S1.6: the caller-supplied `sourceTrust`
        // object now binds at the store layer (the S1 handler
        // resolves it server-side; forged body keys never reach
        // this op). Supersedes the Phase 9 section 5.3 rule.
        assert_eq!(comment["sourceTrust"], json!({ "forged": true }));
        assert_eq!(comment["body"], json!("first note"));

        store
            .set_annotation_reaction(company.id, comment_id, "done", "agent", "agent-1", true)
            .await
            .expect("reaction on");
        store
            .set_annotation_reaction(company.id, comment_id, "done", "agent", "agent-1", true)
            .await
            .expect("reaction on again idempotent");
        let fetched = store
            .get_annotation_thread(company.id, thread_id)
            .await
            .expect("get thread");
        assert_eq!(
            fetched["comments"][0]["reactions"]
                .as_array()
                .expect("reactions")
                .len(),
            1
        );
        store
            .set_annotation_reaction(company.id, comment_id, "done", "agent", "agent-1", false)
            .await
            .expect("reaction off");
        let fetched = store
            .get_annotation_thread(company.id, thread_id)
            .await
            .expect("get thread removed");
        assert_eq!(
            fetched["comments"][0]["reactions"]
                .as_array()
                .expect("reactions")
                .len(),
            0
        );
        let bad = store
            .set_annotation_reaction(company.id, comment_id, "bogus", "agent", "a", true)
            .await
            .expect_err("bogus reaction");
        assert!(matches!(bad, StoreError::InvalidData(_, _)), "{bad:?}");
        let missing = store
            .set_annotation_reaction(company.id, Uuid::now_v7(), "done", "agent", "a", true)
            .await
            .expect_err("unknown comment reaction");
        assert!(matches!(missing, StoreError::NotFound(_)), "{missing:?}");

        let resolved = store
            .update_annotation_thread_status(company.id, thread_id, "resolved", "user-9")
            .await
            .expect("resolve");
        assert_eq!(resolved["status"], json!("resolved"));
        assert_eq!(resolved["resolvedByActorId"], json!("user-9"));
        assert!(resolved["resolvedAt"].is_string());
        assert!(
            store
                .list_open_annotation_threads(company.id, issue.id, document_id)
                .await
                .expect("open list")
                .is_empty()
        );
        assert_eq!(
            store
                .list_annotation_threads(company.id, issue.id, document_id, Some("open"), false)
                .await
                .expect("list open filter")
                .len(),
            0
        );
        let reopened = store
            .update_annotation_thread_status(company.id, thread_id, "open", "user-9")
            .await
            .expect("reopen");
        assert_eq!(reopened["resolvedAt"], Value::Null);

        let remapped = store
            .remap_open_annotation_threads(
                company.id,
                &[
                    (
                        thread_id,
                        json!({
                            "threadId": thread_id.to_string(),
                            "anchor": {
                                "quote": { "exact": "world", "prefix": "p2", "suffix": "s2" },
                                "position": { "normalizedStart": 5 },
                            },
                            "anchorState": "moved",
                            "anchorConfidence": "fuzzy",
                            "anchorReason": "shifted",
                        }),
                    ),
                    (Uuid::now_v7(), json!({ "anchorState": "orphaned" })),
                ],
            )
            .await
            .expect("remap");
        assert_eq!(remapped.len(), 1);
        assert_eq!(remapped[0]["quote"], json!("world"));
        assert_eq!(remapped[0]["anchorState"], json!("moved"));
        assert_eq!(remapped[0]["anchorReason"], json!("shifted"));

        let cross_get = store
            .get_annotation_thread(other.id, thread_id)
            .await
            .expect_err("cross-company get hidden");
        assert!(
            matches!(cross_get, StoreError::NotFound(_)),
            "{cross_get:?}"
        );
    });
}

#[test]
fn reference_mentions_replace_summary_and_delete() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "RF").await;
        let other = make_company(&store, "RO").await;
        let a = make_issue(&store, company.id, "Alpha", None).await;
        let b = make_issue(&store, company.id, "Beta", None).await;
        let c = make_issue(&store, company.id, "Gamma", None).await;
        let labels = |s: &Value| -> Vec<(String, i64)> {
            s.as_array()
                .expect("rows")
                .iter()
                .map(|r| {
                    (
                        r["label"].as_str().expect("label").to_owned(),
                        r["mentionCount"].as_i64().expect("count"),
                    )
                })
                .collect()
        };
        store
            .replace_issue_reference_mentions(
                company.id,
                a.id,
                "title",
                &a.id.to_string(),
                None,
                &[
                    (b.id, "RF-2".to_owned()),
                    (c.id, "RF-3".to_owned()),
                    (b.id, "dup".to_owned()),
                    (a.id, "self".to_owned()),
                ],
            )
            .await
            .expect("seed title mentions");
        let summary = store
            .list_issue_reference_summary(company.id, a.id)
            .await
            .expect("summary a");
        assert_eq!(
            labels(&summary["outbound"]),
            vec![("RF-2".to_owned(), 1), ("RF-3".to_owned(), 1)]
        );
        let inbound_b = store
            .list_issue_reference_summary(company.id, b.id)
            .await
            .expect("summary b");
        assert_eq!(labels(&inbound_b["inbound"]), vec![("RF-1".to_owned(), 1)]);

        store
            .replace_issue_reference_mentions(
                company.id,
                a.id,
                "document",
                "doc-1",
                Some("plan"),
                &[(c.id, "RF-3".to_owned())],
            )
            .await
            .expect("seed document mentions");
        let summary = store
            .list_issue_reference_summary(company.id, a.id)
            .await
            .expect("summary both sources");
        assert_eq!(
            labels(&summary["outbound"]),
            vec![("RF-3".to_owned(), 2), ("RF-2".to_owned(), 1)]
        );

        store
            .replace_issue_reference_mentions(
                company.id,
                a.id,
                "document",
                "doc-1",
                Some("plan"),
                &[],
            )
            .await
            .expect("delete document mentions");
        let summary = store
            .list_issue_reference_summary(company.id, a.id)
            .await
            .expect("summary after delete");
        assert_eq!(
            labels(&summary["outbound"]),
            vec![("RF-2".to_owned(), 1), ("RF-3".to_owned(), 1)]
        );

        let cross = store
            .replace_issue_reference_mentions(
                other.id,
                a.id,
                "title",
                &a.id.to_string(),
                None,
                &[(b.id, "x".to_owned())],
            )
            .await
            .expect_err("cross-company source rejected");
        assert!(matches!(cross, StoreError::Conflict(_)), "{cross:?}");
        let bad_kind = store
            .replace_issue_reference_mentions(company.id, a.id, "bogus", "r", None, &[])
            .await
            .expect_err("bogus kind rejected");
        assert!(
            matches!(bad_kind, StoreError::InvalidData(_, _)),
            "{bad_kind:?}"
        );
    });
}

#[test]
fn cost_breakdowns_group_range_and_money_pin() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "CB").await;
        let agent = make_agent(&store, company.id, "Spender").await;
        let project = store
            .create_project(company.id, None, "Proj", None)
            .await
            .expect("project");
        let goal = store
            .create_goal(
                company.id,
                "Goal",
                paperclip_domain::GoalLevel::Task,
                None,
                None,
            )
            .await
            .expect("goal");
        let issue = make_issue(&store, company.id, "Costed", Some(agent.id)).await;
        let child = make_issue(&store, company.id, "Child", Some(agent.id)).await;
        let now_dt = now();

        let mut e1 = base_cost(company.id);
        e1.agent_id = Some(agent.id);
        e1.project_id = Some(project.id);
        e1.goal_id = Some(goal.id);
        e1.issue_id = Some(issue.id);
        e1.provider = Some("openai".to_owned());
        e1.model = Some("gpt-x".to_owned());
        e1.biller = Some("acme".to_owned());
        e1.billing_type = Some("metered_api".to_owned());
        e1.responsible_user_id = Some("user-1".to_owned());
        e1.input_tokens = 100;
        e1.cached_input_tokens = 30;
        e1.output_tokens = 10;
        e1.amount_sub_cents = 15_000_000;
        store.record_cost(&e1).await.expect("e1");

        let mut e2 = base_cost(company.id);
        e2.agent_id = Some(agent.id);
        e2.provider = Some("anthropic".to_owned());
        e2.model = Some("claude-x".to_owned());
        e2.biller = Some("acme".to_owned());
        e2.billing_type = Some("subscription_included".to_owned());
        e2.status = CostStatus::Estimated;
        e2.input_tokens = 50;
        e2.output_tokens = 5;
        e2.amount_sub_cents = 5_000_000;
        store.record_cost(&e2).await.expect("e2");

        let mut e3 = base_cost(company.id);
        e3.agent_id = Some(agent.id);
        e3.provider = Some("openai".to_owned());
        e3.model = Some("gpt-x".to_owned());
        e3.biller = Some("acme".to_owned());
        e3.billing_type = Some("metered_api".to_owned());
        e3.amount_sub_cents = 7_000_000;
        e3.occurred_at = now_dt - time::Duration::days(30);
        e3.created_at = e3.occurred_at;
        store.record_cost(&e3).await.expect("e3 old");

        let mut e4 = base_cost(company.id);
        e4.agent_id = Some(agent.id);
        e4.issue_id = Some(child.id);
        e4.provider = Some("legacy".to_owned());
        e4.model = Some("m".to_owned());
        e4.amount_sub_cents = 9_000_000;
        e4.occurred_at = now_dt - time::Duration::days(8);
        e4.created_at = e4.occurred_at;
        store.record_cost(&e4).await.expect("e4 old provider");

        let by_agent_model = store
            .costs_by_agent_model(company.id, None, None)
            .await
            .expect("by agent model");
        let openai_row = by_agent_model
            .iter()
            .find(|r| r["provider"] == json!("openai"))
            .expect("openai row");
        assert_eq!(openai_row["agentName"], json!("Spender"));
        assert_eq!(openai_row["inputTokens"], json!(70));
        assert_eq!(openai_row["cachedInputTokens"], json!(30));
        assert_eq!(openai_row["amountSubCents"], json!(22_000_000));
        assert_eq!(openai_row["spendCentsExact"], json!("2.2000000"));
        assert_eq!(openai_row["spendCents"], json!(2.2));
        let anthropic_row = by_agent_model
            .iter()
            .find(|r| r["provider"] == json!("anthropic"))
            .expect("anthropic row");
        assert_eq!(anthropic_row["estimatedEventCount"], json!(1));

        let since = stamp(now_dt - time::Duration::days(1));
        let ranged = store
            .costs_by_agent_model(company.id, Some(&since), None)
            .await
            .expect("ranged by agent model");
        let ranged_openai = ranged
            .iter()
            .find(|r| r["provider"] == json!("openai"))
            .expect("ranged openai row");
        assert_eq!(ranged_openai["amountSubCents"], json!(15_000_000));
        assert_eq!(ranged_openai["spendCentsExact"], json!("1.5000000"));

        let by_biller = store
            .costs_by_biller(company.id, (None, None))
            .await
            .expect("by biller");
        let acme = by_biller
            .iter()
            .find(|r| r["biller"] == json!("acme"))
            .expect("acme row");
        assert_eq!(acme["providerCount"], json!(2));
        assert_eq!(acme["modelCount"], json!(2));
        assert_eq!(acme["costCents"], json!(2.7));
        assert_eq!(acme["subscriptionInputTokens"], json!(50));
        assert_eq!(acme["subscriptionOutputTokens"], json!(5));

        // Each report comes to the same sum.
        let whole = store.cost_summary(company.id, (None, None)).await;
        let whole = whole.expect("summary");
        assert_eq!(whole["spendCentsExact"], json!("3.6000000"));
        assert_eq!(whole["eventCount"], json!(4));
        assert_eq!(whole["estimatedEventCount"], json!(1));
        assert_eq!(whole["pricingComplete"], json!(true));
        let by_agent = store.costs_by_agent(company.id, (None, None)).await;
        let by_agent = by_agent.expect("by agent");
        assert_eq!(by_agent.len(), 1);
        assert_eq!(by_agent[0]["agentName"], json!("Spender"));
        assert_eq!(by_agent[0]["costCents"], whole["spendCents"]);
        assert_eq!(by_agent[0]["inputTokens"], json!(120));
        assert_eq!(by_agent[0]["subscriptionInputTokens"], json!(50));
        let recent = store.costs_by_agent(company.id, (Some(&since), None)).await;
        assert_eq!(recent.expect("ranged")[0]["costCents"], json!(2.0));

        let by_project = store
            .costs_by_project(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                None,
                None,
            )
            .await
            .expect("by project");
        let proj_row = by_project
            .iter()
            .find(|r| r["projectId"] == json!(project.id.to_string()))
            .expect("project row");
        assert_eq!(proj_row["projectName"], json!("Proj"));
        assert_eq!(proj_row["amountSubCents"], json!(15_000_000));
        assert!(
            by_project.iter().any(|r| r["projectId"] == Value::Null),
            "null project group present: {by_project:?}"
        );

        let issue_summary = store
            .issue_cost_summary(company.id, issue.id)
            .await
            .expect("issue summary");
        assert_eq!(issue_summary["amountSubCents"], json!(15_000_000));
        assert_eq!(issue_summary["includeDescendants"], json!(false));
        assert_eq!(issue_summary["eventCount"], json!(1));

        let windows = store.window_spend(company.id).await.expect("window spend");
        assert!(
            windows
                .iter()
                .any(|r| r["provider"] == json!("openai") && r["window"] == json!("5h")),
            "recent openai in 5h: {windows:?}"
        );
        assert!(
            windows.iter().all(|r| r["provider"] != json!("legacy")),
            "8-day-old provider in no window: {windows:?}"
        );

        let mut bad_goal = base_cost(company.id);
        bad_goal.goal_id = Some(Uuid::now_v7());
        let err = store
            .record_cost(&bad_goal)
            .await
            .expect_err("unknown goal rejected");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
    });
}

#[test]
fn budget_overview_counts_and_resolve_lifecycle() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "BO").await;
        let agent = make_agent(&store, company.id, "Holder").await;
        store
            .set_agent_status(agent.id, paperclip_domain::AgentStatus::Paused)
            .await
            .expect("pause agent");
        let policy = store
            .set_budget(
                company.id,
                (Scope::Agent, agent.id, MONTHLY),
                &BudgetChange {
                    cents: Some(1000),
                    ..BudgetChange::default()
                },
                None,
            )
            .await
            .expect("policy");
        let policy_id: Uuid = policy["id"]
            .as_str()
            .expect("policy id")
            .parse()
            .expect("uuid");
        let overview = store.budget_overview(company.id).await.expect("overview");
        assert_eq!(overview["policies"].as_array().expect("policies").len(), 1);
        assert_eq!(overview["pausedAgentCount"], json!(1));
        assert_eq!(overview["pausedProjectCount"], json!(0));
        assert_eq!(overview["pendingApprovalCount"], json!(0));

        let approval = store
            .create_approval(
                company.id,
                ApprovalType::BudgetOverrideRequired,
                None,
                Some("user-1"),
                &json!({}),
            )
            .await
            .expect("approval");
        let start = now();
        let end = start + time::Duration::days(30);
        let incident_id = store
            .open_budget_incident(
                company.id,
                policy_id,
                "agent",
                &agent.id.to_string(),
                MONTHLY,
                start,
                end,
                "hard_stop",
                1000,
                1500,
                Some(approval.id),
            )
            .await
            .expect("open incident");
        let overview = store
            .budget_overview(company.id)
            .await
            .expect("overview open");
        assert_eq!(
            overview["activeIncidents"]
                .as_array()
                .expect("incidents")
                .len(),
            1
        );
        assert_eq!(
            overview["activeIncidents"][0]["approvalStatus"],
            json!("pending")
        );
        assert_eq!(overview["pendingApprovalCount"], json!(1));

        let keep = async |incident| {
            store
                .answer_incident(company.id, incident, Answer::KeepPaused, ("ann", None))
                .await
        };
        let resolved = keep(incident_id).await.expect("resolve");
        assert_eq!(resolved["status"], json!("dismissed"));
        assert_eq!(resolved["approvalStatus"], json!("rejected"));
        assert!(resolved["resolvedAt"].is_string());
        assert!(
            store
                .list_open_budget_incidents(company.id)
                .await
                .expect("open after resolve")
                .is_empty()
        );
        let again = keep(incident_id)
            .await
            .expect_err("double resolve rejected");
        assert!(matches!(again, StoreError::Conflict(_)), "{again:?}");
        let absent = keep(Uuid::now_v7())
            .await
            .expect_err("absent resolve rejected");
        assert!(matches!(absent, StoreError::NotFound(_)), "{absent:?}");
    });
}
