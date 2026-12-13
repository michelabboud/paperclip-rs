//! Issue tree control against isolated SQLite stores.

use std::future::Future;
use std::sync::Barrier;

use paperclip_db::tree_control::{HoldOptions, HoldStatus, TreeHoldCreated, TreeMode};
use paperclip_db::{NewIssue, Store, StoreError, StoreResult};
use paperclip_domain::{
    AdapterType, AgentRole, HeartbeatRun, HeartbeatRunStatus, IssuePriority, IssueStatus,
};
use serde_json::json;
use uuid::Uuid;

const ACTOR: &str = "test-board";
const STAMP: &str = "2026-12-13T00:00:00.000Z";

fn run<F: Future>(future: F) -> F::Output {
    sqlx::test_block_on(future)
}

struct Fixture {
    store: Store,
    company: Uuid,
    agent: Uuid,
}

impl Fixture {
    async fn memory() -> Self {
        Self::new(Store::connect_memory().await.unwrap(), "TREE").await
    }

    async fn new(store: Store, prefix: &str) -> Self {
        let company = store.create_company(prefix, prefix).await.unwrap().id;
        let agent = store
            .create_agent(
                company,
                "Worker",
                AgentRole::Engineer,
                &AdapterType::new("process").unwrap(),
                &json!({}),
                None,
                false,
            )
            .await
            .unwrap()
            .id;
        Self {
            store,
            company,
            agent,
        }
    }

    async fn issue(&self, parent: Option<Uuid>, status: IssueStatus) -> Uuid {
        self.issue_with_blockers(parent, status, vec![]).await
    }

    async fn issue_with_blockers(
        &self,
        parent: Option<Uuid>,
        status: IssueStatus,
        blockers: Vec<Uuid>,
    ) -> Uuid {
        let issue = self
            .store
            .create_issue(
                self.company,
                NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: parent,
                    title: "Phase 44 fixture".into(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: Some(self.agent),
                    assignee_user_id: None,
                    blocked_by_issue_ids: blockers,
                },
            )
            .await
            .unwrap();
        self.store
            .set_issue_status(issue.id, status, None)
            .await
            .unwrap();
        issue.id
    }

    async fn move_issue(&self, issue: Uuid, parent: Uuid) {
        sqlx::query("UPDATE issues SET parent_id = ? WHERE id = ? AND company_id = ?")
            .bind(parent.to_string())
            .bind(issue.to_string())
            .bind(self.company.to_string())
            .execute(self.store.pool())
            .await
            .unwrap();
    }

    async fn hold(&self, issue: Uuid, mode: TreeMode) -> TreeHoldCreated {
        self.store
            .create_issue_tree_hold(self.company, issue, mode, HoldOptions::default(), ACTOR)
            .await
            .unwrap()
    }

    async fn release(&self, root: Uuid, hold: Uuid) {
        self.store
            .release_issue_tree_hold(self.company, root, hold, HoldOptions::default(), ACTOR)
            .await
            .unwrap();
    }

    async fn enqueue(&self, issue: Uuid, key: Option<&str>) -> StoreResult<HeartbeatRun> {
        self.store
            .enqueue_wakeup(
                self.company,
                self.agent,
                Some(issue),
                "assignment",
                None,
                &json!({"issueId": issue}),
                key,
                None,
                None,
            )
            .await
    }

    async fn claim(&self) -> Option<HeartbeatRun> {
        self.store.claim_next_run(self.agent).await.unwrap()
    }

    async fn queue_count(&self, issue: Uuid) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM heartbeat_runs WHERE company_id = ? AND issue_id = ? AND status = 'queued'")
            .bind(self.company.to_string()).bind(issue.to_string()).fetch_one(self.store.pool()).await.unwrap()
    }
}

#[test]
fn migration_0058_and_company_scoping() {
    run(async {
        let a = Fixture::memory().await;
        let b = Fixture::new(a.store.clone(), "OTHR").await;
        let root = a.issue(None, IssueStatus::Todo).await;
        let other_root = b.issue(None, IssueStatus::Todo).await;
        // A legacy cross-company parent pointer must not cross traversal,
        // even though the original issues.parent_id FK allows this row.
        b.move_issue(other_root, root).await;
        let hold = a.hold(root, TreeMode::Pause).await;
        assert_eq!(hold.preview.totals.total_issues, 1);
        assert!(
            b.store
                .active_issue_tree_pause(b.company, other_root)
                .await
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            a.store
                .get_issue_tree_hold(b.company, other_root, hold.hold.id)
                .await,
            Err(StoreError::NotFound(_))
        ));
        assert!(matches!(
            a.store
                .preview_issue_tree_control(b.company, root, TreeMode::Pause, None, ACTOR)
                .await,
            Err(StoreError::NotFound(_))
        ));
        assert!(
            a.store
                .list_issue_tree_holds(b.company, root, None, None, true)
                .await
                .unwrap()
                .is_empty()
        );
        let mismatch = sqlx::query(
            "INSERT INTO issue_tree_holds (id, company_id, root_issue_id, mode, created_at, updated_at) \
             VALUES (?, ?, ?, 'pause', ?, ?)",
        )
        .bind(Uuid::new_v4().to_string()).bind(b.company.to_string()).bind(root.to_string())
        .bind(STAMP).bind(STAMP).execute(a.store.pool()).await;
        assert!(
            matches!(mismatch, Err(sqlx::Error::Database(err)) if err.is_foreign_key_violation())
        );
        let version: String = sqlx::query_scalar("SELECT MAX(version) FROM schema_migrations")
            .fetch_one(a.store.pool())
            .await
            .unwrap();
        assert_eq!(version, "0058_issue_tree_control");
    });
}

#[test]
fn enqueue_gate_records_a_deferral_and_never_creates_a_run() {
    run(async {
        let f = Fixture::memory().await;
        let root = f.issue(None, IssueStatus::Todo).await;
        let hold = f.hold(root, TreeMode::Pause).await;
        let child = f.issue(Some(root), IssueStatus::Todo).await;
        assert!(matches!(f.enqueue(child, Some("manual")).await,
            Err(StoreError::IssuePaused(gate)) if gate.hold_id == hold.hold.id && gate.issue_id == child));
        assert_eq!(f.queue_count(child).await, 0);
        let receipt: (String, Option<String>) = sqlx::query_as(
            "SELECT status, run_id FROM agent_wakeup_requests WHERE idempotency_key = 'manual'",
        )
        .fetch_one(f.store.pool())
        .await
        .unwrap();
        assert_eq!(receipt, ("skipped".into(), None));
        let diagnostics = f
            .store
            .get_wake_diagnostics(f.company, child, STAMP)
            .await
            .unwrap();
        assert_eq!(
            diagnostics["wakes"][0]["action"],
            "issue.tree_hold_wakeup_deferred"
        );
        assert_eq!(
            diagnostics["wakes"][0]["details"]["holdId"],
            json!(hold.hold.id)
        );
        f.release(root, hold.hold.id).await;
        assert!(
            f.claim().await.is_none(),
            "skipped enqueue is not an interrupted run"
        );
        assert_eq!(
            f.enqueue(child, Some("manual")).await.unwrap().status,
            HeartbeatRunStatus::Queued
        );
    });
}

#[test]
fn direct_enqueue_and_checkout_gate_rechecks_idempotent_replay() {
    run(async {
        let f = Fixture::memory().await;
        let root = f.issue(None, IssueStatus::Todo).await;
        let child = f.issue(None, IssueStatus::Todo).await;
        let queued = f.enqueue(child, Some("checkout-key")).await.unwrap();
        f.hold(root, TreeMode::Pause).await;
        f.move_issue(child, root).await;
        let replay = f
            .store
            .enqueue_and_checkout(
                f.company,
                f.agent,
                child,
                "checkout",
                None,
                &json!({}),
                Some("checkout-key"),
                None,
                None,
            )
            .await;
        assert!(
            matches!(replay, Err(StoreError::IssuePaused(_))),
            "{replay:?}"
        );
        assert!(!f.store.get_issue(child).await.unwrap().is_locked());
        assert_eq!(
            f.store.get_run(queued.id).await.unwrap().status,
            HeartbeatRunStatus::Queued
        );
    });
}

#[test]
fn explicit_run_checkout_gate_rechecks_the_issue_current_ancestry() {
    run(async {
        let f = Fixture::memory().await;
        let root = f.issue(None, IssueStatus::Todo).await;
        let child = f.issue(None, IssueStatus::Todo).await;
        let queued = f.enqueue(child, None).await.unwrap();
        f.hold(root, TreeMode::Pause).await;
        f.move_issue(child, root).await;
        let checkout = f.store.checkout_issue(child, f.agent, queued.id).await;
        assert!(
            matches!(checkout, Err(StoreError::IssuePaused(_))),
            "{checkout:?}"
        );
        assert!(!f.store.get_issue(child).await.unwrap().is_locked());
    });
}

#[test]
fn claim_gate_suppresses_work_moved_into_a_hold_and_resumes_it_after_move_out() {
    run(async {
        let f = Fixture::memory().await;
        let root = f.issue(None, IssueStatus::Todo).await;
        let destination = f.issue(None, IssueStatus::Todo).await;
        let child = f.issue(None, IssueStatus::Todo).await;
        let queued = f.enqueue(child, None).await.unwrap();
        let hold = f.hold(root, TreeMode::Pause).await;
        f.move_issue(child, root).await;
        assert!(f.claim().await.is_none());
        let refused = f.store.get_run(queued.id).await.unwrap();
        assert_eq!(refused.status, HeartbeatRunStatus::Cancelled);
        assert!(refused.started_at.is_none());
        f.move_issue(child, destination).await;
        f.release(root, hold.hold.id).await;
        let resumed = f.claim().await.unwrap();
        assert_eq!(resumed.issue_id, Some(child));
        assert_ne!(resumed.id, queued.id);
        assert!(f.claim().await.is_none(), "resume is at most once");
    });
}

#[test]
fn pre_execute_gate_catches_a_hold_after_claim_and_checkout() {
    run(async {
        let f = Fixture::memory().await;
        let root = f.issue(None, IssueStatus::Todo).await;
        let child = f.issue(None, IssueStatus::Todo).await;
        let work = f.enqueue(child, None).await.unwrap();
        let claimed = f.claim().await.unwrap();
        assert_eq!(claimed.id, work.id);
        f.store
            .checkout_issue(child, f.agent, work.id)
            .await
            .unwrap();
        f.hold(root, TreeMode::Pause).await;
        f.move_issue(child, root).await;
        let after = f.store.admit_heartbeat_execution(&claimed).await.unwrap();
        assert_eq!(after.0.status, HeartbeatRunStatus::Cancelled);
        assert!(!f.store.get_issue(child).await.unwrap().is_locked());
    });
}

#[test]
fn resume_claim_waits_for_the_interrupted_executor_to_exit() {
    run(async {
        let f = Fixture::memory().await;
        let issue = f.issue(None, IssueStatus::Todo).await;
        f.enqueue(issue, None).await.unwrap();
        let running = f.claim().await.unwrap();
        f.store
            .checkout_issue(issue, f.agent, running.id)
            .await
            .unwrap();
        let (admitted, _) = f.store.admit_heartbeat_execution(&running).await.unwrap();
        assert_eq!(admitted.status, HeartbeatRunStatus::Running);

        let hold = f.hold(issue, TreeMode::Pause).await;
        assert_eq!(
            f.store.get_run(running.id).await.unwrap().status,
            HeartbeatRunStatus::Cancelled
        );
        assert_eq!(
            f.store.get_issue(issue).await.unwrap().execution_run_id,
            Some(running.id)
        );
        f.release(issue, hold.hold.id).await;
        assert_eq!(f.queue_count(issue).await, 1);
        assert!(
            f.claim().await.is_none(),
            "the cancelled executor still owns checkout"
        );

        f.store.finish_heartbeat_execution(&running).await.unwrap();
        assert!(!f.store.get_issue(issue).await.unwrap().is_locked());
        assert_eq!(f.claim().await.unwrap().issue_id, Some(issue));
    });
}

#[test]
fn verified_comment_wake_respects_actor_comment_issue_and_source() {
    run(async {
        let f = Fixture::memory().await;
        let root = f.issue(None, IssueStatus::Todo).await;
        let child = f.issue(Some(root), IssueStatus::Todo).await;
        let other = f.issue(None, IssueStatus::Todo).await;
        let comment = f
            .store
            .create_comment(
                f.company,
                child,
                None,
                Some(ACTOR),
                None,
                "Answer this",
                None,
                None,
            )
            .await
            .unwrap();
        let other_comment = f
            .store
            .create_comment(
                f.company,
                other,
                None,
                Some(ACTOR),
                None,
                "Other issue",
                None,
                None,
            )
            .await
            .unwrap();
        let hold = f.hold(root, TreeMode::Pause).await;
        let payload = json!({"issueId": child, "commentId": comment, "wakeReason": "issue_commented", "source": "issue.comment"});
        let mut cases = vec![
            (payload.clone(), "agent", ACTOR),
            (payload.clone(), "user", "other-user"),
        ];
        let mut forged = payload.clone();
        forged["source"] = json!("manual");
        cases.push((forged, "user", ACTOR));
        let mut forged = payload.clone();
        forged["commentId"] = json!(other_comment);
        cases.push((forged, "user", ACTOR));
        for (payload, actor_type, actor_id) in cases {
            let result = f
                .store
                .enqueue_wakeup(
                    f.company,
                    f.agent,
                    Some(child),
                    "automation",
                    Some("system"),
                    &payload,
                    None,
                    Some(actor_type),
                    Some(actor_id),
                )
                .await;
            assert!(
                matches!(result, Err(StoreError::IssuePaused(_))),
                "{result:?}"
            );
        }
        let verified = f
            .store
            .enqueue_wakeup(
                f.company,
                f.agent,
                Some(child),
                "automation",
                Some("system"),
                &payload,
                None,
                Some("user"),
                Some(ACTOR),
            )
            .await
            .unwrap();
        let claimed = f.claim().await.unwrap();
        assert_eq!(claimed.id, verified.id);
        let checked_out = f
            .store
            .checkout_issue(child, f.agent, claimed.id)
            .await
            .unwrap();
        assert_eq!(checked_out.checkout_run_id, Some(claimed.id));
        assert_eq!(
            f.store
                .admit_heartbeat_execution(&claimed)
                .await
                .unwrap()
                .0
                .status,
            HeartbeatRunStatus::Running
        );
        assert_eq!(
            f.store
                .active_issue_tree_pause(f.company, child)
                .await
                .unwrap()
                .unwrap()
                .hold_id,
            hold.hold.id
        );
    });
}

#[test]
fn tampering_with_the_live_wake_receipt_prevents_the_claim_waiver() {
    run(async {
        let f = Fixture::memory().await;
        let root = f.issue(None, IssueStatus::Todo).await;
        let comment = f
            .store
            .create_comment(
                f.company,
                root,
                None,
                Some(ACTOR),
                None,
                "Answer this",
                None,
                None,
            )
            .await
            .unwrap();
        f.hold(root, TreeMode::Pause).await;
        let wake = f.store.enqueue_wakeup(
            f.company, f.agent, Some(root), "automation", None,
            &json!({"issueId": root, "commentId": comment, "wakeReason": "issue_comment_mentioned", "source": "comment.mention"}),
            None, Some("user"), Some(ACTOR),
        ).await.unwrap();
        sqlx::query("UPDATE issue_comments SET deleted_at = ? WHERE id = ?")
            .bind(STAMP)
            .bind(comment.to_string())
            .execute(f.store.pool())
            .await
            .unwrap();
        assert!(f.claim().await.is_none());
        assert_eq!(
            f.store.get_run(wake.id).await.unwrap().status,
            HeartbeatRunStatus::Cancelled
        );
    });
}

#[test]
fn duplicate_and_overlapping_holds_resume_only_after_the_final_release() {
    run(async {
        let f = Fixture::memory().await;
        let root = f.issue(None, IssueStatus::Todo).await;
        let child = f.issue(Some(root), IssueStatus::InProgress).await;
        let before = f.enqueue(child, None).await.unwrap();
        let first = f.hold(root, TreeMode::Pause).await;
        let duplicate = f.hold(root, TreeMode::Pause).await;
        let nested = f.hold(child, TreeMode::Pause).await;
        assert_eq!(duplicate.preview.totals.affected_issues, 0);
        assert_eq!(nested.preview.issues[0].skip_reason, Some("already_held"));
        assert_eq!(
            f.store.get_issue(child).await.unwrap().status,
            IssueStatus::InProgress
        );
        assert_eq!(
            f.store.get_run(before.id).await.unwrap().status,
            HeartbeatRunStatus::Cancelled
        );
        f.release(root, first.hold.id).await;
        assert!(f.claim().await.is_none());
        let resume = f.hold(root, TreeMode::Resume).await;
        assert_eq!(resume.hold.status, HoldStatus::Released);
        let ids = resume.resumed_pause_hold_ids.unwrap();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&duplicate.hold.id) && ids.contains(&nested.hold.id));
        assert_eq!(f.queue_count(child).await, 1);
        assert!(
            f.store
                .active_issue_tree_pause(f.company, child)
                .await
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            f.store
                .release_issue_tree_hold(
                    f.company,
                    root,
                    duplicate.hold.id,
                    HoldOptions::default(),
                    ACTOR
                )
                .await,
            Err(StoreError::Conflict(_))
        ));
    });
}

#[test]
fn resume_applies_only_to_executable_current_assignees_and_keeps_dependencies() {
    run(async {
        let f = Fixture::memory().await;
        let root = f.issue(None, IssueStatus::Backlog).await;
        let review = f.issue(Some(root), IssueStatus::InReview).await;
        let blocker = f.issue(None, IssueStatus::Todo).await;
        let blocked = f
            .issue_with_blockers(Some(root), IssueStatus::Todo, vec![blocker])
            .await;
        let reassigned = f.issue(Some(root), IssueStatus::Todo).await;
        let old_agent = f.agent;
        f.enqueue(review, None).await.unwrap();
        f.enqueue(blocked, None).await.unwrap();
        f.enqueue(reassigned, None).await.unwrap();
        let pause = f.hold(root, TreeMode::Pause).await;
        let new_agent = f
            .store
            .create_agent(
                f.company,
                "New owner",
                AgentRole::Engineer,
                &AdapterType::new("process").unwrap(),
                &json!({}),
                None,
                false,
            )
            .await
            .unwrap();
        sqlx::query("UPDATE issues SET assignee_agent_id = ? WHERE id = ?")
            .bind(new_agent.id.to_string())
            .bind(reassigned.to_string())
            .execute(f.store.pool())
            .await
            .unwrap();
        f.release(root, pause.hold.id).await;
        assert_eq!(f.queue_count(blocked).await, 0);
        assert_eq!(f.queue_count(reassigned).await, 0);
        let resumed = f.claim().await.unwrap();
        assert_eq!(resumed.issue_id, Some(review));
        assert_eq!(
            f.store
                .checkout_issue(review, old_agent, resumed.id)
                .await
                .unwrap()
                .checkout_run_id,
            Some(resumed.id)
        );
    });
}

#[test]
fn cancel_cleans_active_and_unclaimed_work_and_restore_skips_changed_members() {
    run(async {
        let f = Fixture::memory().await;
        let root = f.issue(None, IssueStatus::InProgress).await;
        let changed = f.issue(Some(root), IssueStatus::Todo).await;
        let terminal = f.issue(Some(root), IssueStatus::Done).await;
        let orphan = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO agent_wakeup_requests (id, company_id, agent_id, source, status, payload, requested_at, created_at, updated_at) \
             VALUES (?, ?, ?, 'assignment', 'deferred_issue_execution', ?, ?, ?, ?)",
        )
        .bind(orphan.to_string()).bind(f.company.to_string()).bind(f.agent.to_string())
        .bind(json!({"issueId": changed}).to_string()).bind(STAMP).bind(STAMP).bind(STAMP)
        .execute(f.store.pool()).await.unwrap();
        let queued = f.enqueue(root, None).await.unwrap();
        let running = f.claim().await.unwrap();
        assert_eq!(running.id, queued.id);
        f.store
            .checkout_issue(root, f.agent, running.id)
            .await
            .unwrap();
        let cancel = f.hold(root, TreeMode::Cancel).await;
        assert_eq!(cancel.interrupted_run_ids, vec![running.id]);
        assert_eq!(
            f.store.get_run(running.id).await.unwrap().status,
            HeartbeatRunStatus::Cancelled
        );
        let orphan_status: String =
            sqlx::query_scalar("SELECT status FROM agent_wakeup_requests WHERE id = ?")
                .bind(orphan.to_string())
                .fetch_one(f.store.pool())
                .await
                .unwrap();
        assert_eq!(orphan_status, "cancelled");
        let current = f.store.get_issue(root).await.unwrap();
        assert_eq!(current.status, IssueStatus::Cancelled);
        assert!(!current.is_locked());
        assert_eq!(
            f.store.get_issue(terminal).await.unwrap().status,
            IssueStatus::Done
        );
        f.store
            .set_issue_status(changed, IssueStatus::Blocked, None)
            .await
            .unwrap();
        let restore = f.hold(root, TreeMode::Restore).await;
        assert_eq!(restore.hold.status, HoldStatus::Released);
        assert_eq!(
            f.store.get_issue(root).await.unwrap().status,
            IssueStatus::Todo
        );
        assert_eq!(
            f.store.get_issue(changed).await.unwrap().status,
            IssueStatus::Blocked
        );
        assert!(
            restore
                .preview
                .issues
                .iter()
                .any(|issue| issue.id == changed
                    && issue.skip_reason == Some("changed_after_cancel"))
        );
        assert!(
            restore
                .preview
                .warnings
                .iter()
                .any(|warning| warning.code == "restore_conflicts_present")
        );
        assert_eq!(
            f.store
                .get_issue_tree_hold(f.company, root, cancel.hold.id)
                .await
                .unwrap()
                .status,
            HoldStatus::Released,
        );
        assert!(f.claim().await.is_none());
    });
}

#[test]
fn depth_over_one_hundred_and_an_ancestry_cycle_do_not_escape_a_hold() {
    run(async {
        let f = Fixture::memory().await;
        let root = f.issue(None, IssueStatus::Todo).await;
        let mut tail = root;
        for _ in 0..110 {
            tail = f.issue(Some(tail), IssueStatus::Todo).await;
        }
        f.move_issue(root, tail).await;
        let hold = f.hold(root, TreeMode::Pause).await;
        assert_eq!(hold.preview.issues.len(), 111);
        assert_eq!(hold.preview.issues.last().unwrap().depth, 110);
        assert!(
            matches!(f.enqueue(tail, None).await, Err(StoreError::IssuePaused(gate)) if gate.root_issue_id == root)
        );
        f.store
            .release_issue_tree_hold(
                f.company,
                root,
                hold.hold.id,
                HoldOptions {
                    metadata: json!({"wakeAgents": true}).as_object().cloned(),
                    ..Default::default()
                },
                ACTOR,
            )
            .await
            .unwrap();
        assert_eq!(f.queue_count(tail).await, 1);
        let total: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM heartbeat_runs WHERE status = 'queued'")
                .fetch_one(f.store.pool())
                .await
                .unwrap();
        assert_eq!(total, 111);
        assert!(matches!(
            f.enqueue(tail, None).await,
            Err(StoreError::Conflict(_))
        ));
        assert!(
            f.store
                .active_issue_tree_pause(f.company, tail)
                .await
                .unwrap()
                .is_none()
        );
    });
}

struct ScratchDb(std::path::PathBuf);

impl Drop for ScratchDb {
    fn drop(&mut self) {
        // The directory is created atomically for this test and contains only
        // this fixture's SQLite file and its possible sidecars.
        for name in ["race.db", "race.db-shm", "race.db-wal"] {
            let _ = std::fs::remove_file(self.0.join(name));
        }
        let _ = std::fs::remove_dir(&self.0);
    }
}

#[test]
fn create_hold_and_claim_serialize_across_independent_sqlite_pools() {
    let scratch =
        ScratchDb(std::env::temp_dir().join(format!("paperclip-phase44-{}", Uuid::new_v4())));
    std::fs::create_dir(&scratch.0).unwrap();
    let url = format!("sqlite://{}?mode=rwc", scratch.0.join("race.db").display());
    let fixture = run(async { Fixture::new(Store::connect(&url).await.unwrap(), "RACE").await });
    let dispatcher = run(Store::connect(&url)).unwrap();
    for _ in 0..12 {
        let issue = run(fixture.issue(None, IssueStatus::Todo));
        let queued = run(fixture.enqueue(issue, None)).unwrap();
        let start = Barrier::new(2);
        let claimed = std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                start.wait();
                run(dispatcher.claim_next_run(fixture.agent)).unwrap()
            });
            start.wait();
            let pause = run(fixture.hold(issue, TreeMode::Pause));
            assert_eq!(pause.hold.status, HoldStatus::Active);
            worker.join().unwrap()
        });
        let stopped = run(dispatcher.get_run(queued.id)).unwrap();
        assert_eq!(stopped.status, HeartbeatRunStatus::Cancelled);
        match claimed {
            Some(claimed) => {
                assert_eq!(claimed.id, stopped.id);
                assert_eq!(claimed.status, HeartbeatRunStatus::Running);
                assert!(stopped.started_at.is_some(), "claim won before the pause");
            }
            None => assert!(
                stopped.started_at.is_none(),
                "winning pause prevented start"
            ),
        }
        assert!(
            run(dispatcher.claim_next_run(fixture.agent))
                .unwrap()
                .is_none()
        );
    }
    run(dispatcher.pool().close());
    run(fixture.store.pool().close());
}
