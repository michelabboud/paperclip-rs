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

use paperclip_db::{NewIssue, Store, StoreError};
use paperclip_domain::{
    AdapterType, Agent, AgentRole, ApprovalStatus, ApprovalType, Company, CostEvent, CostStatus,
    HeartbeatRunStatus, Issue, IssuePriority, now,
};
use serde_json::json;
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
        let summary = store.cost_summary(company.id).await.expect("cost summary");
        assert_eq!(summary["totalAmountSubCents"], json!(AMOUNT));

        // The charge occurred now, so it is inside this month's spend.
        let spent = store.spent_this_month(company.id).await.expect("spent");
        assert!(spent >= AMOUNT, "spent {spent} must cover {AMOUNT}");
    });
}

// -- (9) agent API keys ---------------------------------------------------------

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
            .list_activity_since(company.id, None, 10)
            .await
            .expect("since none");
        assert_eq!(all.len(), 3);
        let actions: Vec<&str> = all.iter().map(|r| r["action"].as_str().unwrap()).collect();
        assert_eq!(actions, ["first", "second", "third"]);
        let after_first = key(&all[0]);
        let rest = store
            .list_activity_since(company.id, Some(&after_first), 10)
            .await
            .expect("since first");
        let rest_actions: Vec<&str> = rest.iter().map(|r| r["action"].as_str().unwrap()).collect();
        assert_eq!(rest_actions, ["second", "third"]);
        let after_last = key(&all[2]);
        let empty = store
            .list_activity_since(company.id, Some(&after_last), 10)
            .await
            .expect("since last");
        assert!(empty.is_empty());
    });
}
