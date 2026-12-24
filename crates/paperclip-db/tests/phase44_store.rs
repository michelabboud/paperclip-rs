//! Issue tree control against isolated SQLite stores.

use std::future::Future;
use std::sync::Barrier;
use std::time::Duration;

use paperclip_db::tree_control::{
    HoldOptions, HoldStatus, TreeControlActor, TreeHoldCreated, TreeMode,
};
use paperclip_db::{AgentUpdate, NewIssue, RunSettlement, Store, StoreError, StoreResult};
use paperclip_domain::{
    AdapterType, AgentRole, HeartbeatRun, HeartbeatRunStatus, IssuePriority, IssueStatus,
};
use serde_json::json;
use uuid::Uuid;

const ACTOR: &str = "test-board";
const STAMP: &str = "2026-12-13T00:00:00.000Z";
const OLD_STAMP: &str = "2000-01-01T00:00:00.000Z";

fn board() -> TreeControlActor {
    TreeControlActor {
        user_id: ACTOR.into(),
        instance_admin: true,
    }
}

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
            .create_issue_tree_hold(self.company, issue, mode, HoldOptions::default(), &board())
            .await
            .unwrap()
    }

    async fn release(&self, root: Uuid, hold: Uuid) {
        self.store
            .release_issue_tree_hold(self.company, root, hold, HoldOptions::default(), &board())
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
fn migration_0059_and_company_scoping() {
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
                .preview_issue_tree_control(b.company, root, TreeMode::Pause, None, &board())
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
        assert_eq!(version, "0074_remote_agent_profiles");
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

        f.store
            .settle_heartbeat_execution(
                &running,
                HeartbeatRunStatus::Cancelled,
                &RunSettlement::default(),
            )
            .await
            .unwrap();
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
                    &board()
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
                &board(),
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
        for name in ["race.db", "race.db-shm", "race.db-wal", "release"] {
            let _ = std::fs::remove_file(self.0.join(name));
        }
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn contended_stores() -> (ScratchDb, Fixture, Store) {
    let scratch =
        ScratchDb(std::env::temp_dir().join(format!("paperclip-phase44-{}", Uuid::new_v4())));
    std::fs::create_dir(&scratch.0).unwrap();
    let url = format!("sqlite://{}?mode=rwc", scratch.0.join("race.db").display());
    let fixture = run(async { Fixture::new(Store::connect(&url).await.unwrap(), "RACE").await });
    let writer = run(Store::connect(&url)).unwrap();
    (scratch, fixture, writer)
}

fn behind_sqlite_writer<T: Send>(
    writer: sqlx::Transaction<'_, sqlx::Any>,
    operation: impl Future<Output = StoreResult<T>> + Send,
) -> StoreResult<T> {
    let started = Barrier::new(2);
    std::thread::scope(|scope| {
        let task = scope.spawn(|| {
            run(async {
                started.wait();
                operation.await
            })
        });
        started.wait();
        std::thread::sleep(Duration::from_millis(400));
        let finished_while_locked = task.is_finished();
        run(writer.commit()).unwrap();
        let result = task.join().unwrap()?;
        assert!(!finished_while_locked, "writer did not wait for the lock");
        Ok(result)
    })
}

#[test]
fn sqlite_writer_contention_accepts_interaction() {
    let (_scratch, f, writer) = contended_stores();
    let issue = run(f.issue(None, IssueStatus::Todo));
    let interaction = Uuid::new_v4();
    run(sqlx::query(
        "INSERT INTO issue_thread_interactions
         (id, company_id, issue_id, kind, payload, created_at, updated_at)
         VALUES (?, ?, ?, 'request_item_verdicts', ?, ?, ?)",
    )
    .bind(interaction.to_string())
    .bind(f.company.to_string())
    .bind(issue.to_string())
    .bind(json!({"items": [{"id": "a", "label": "A"}]}).to_string())
    .bind(STAMP)
    .bind(STAMP)
    .execute(f.store.pool()))
    .unwrap();
    let lock = run(writer.pool().begin_with("BEGIN IMMEDIATE")).unwrap();
    let result = behind_sqlite_writer(
        lock,
        f.store.apply_interaction_verdicts(
            f.company,
            issue,
            interaction,
            &json!({"verdicts": [{"id": "a", "verdict": "approve"}]}),
            None,
            None,
            Some(ACTOR.into()),
            STAMP,
        ),
    )
    .unwrap();
    assert_eq!(result["interaction"]["status"], "answered");
}

#[test]
fn sqlite_writer_contention_merges_agent_update_after_waiting() {
    let (_scratch, f, writer) = contended_stores();
    let mut lock = run(writer.pool().begin_with("BEGIN IMMEDIATE")).unwrap();
    run(
        sqlx::query("UPDATE agents SET title = 'Concurrent title' WHERE id = ?")
            .bind(f.agent.to_string())
            .execute(&mut *lock),
    )
    .unwrap();
    let updated = behind_sqlite_writer(
        lock,
        f.store.update_agent(
            f.agent,
            AgentUpdate {
                name: Some("Updated name".into()),
                ..Default::default()
            },
        ),
    )
    .unwrap();
    assert_eq!(updated.name, "Updated name");
    assert_eq!(updated.title.as_deref(), Some("Concurrent title"));
}

#[test]
fn sqlite_writer_contention_stamps_run_execution_policy() {
    let (_scratch, f, writer) = contended_stores();
    let issue = run(f.issue(None, IssueStatus::Todo));
    let queued = run(f.enqueue(issue, None)).unwrap();
    assert_eq!(run(f.claim()).unwrap().id, queued.id);
    let lock = run(writer.pool().begin_with("BEGIN IMMEDIATE")).unwrap();
    let policy = json!({"trustPreset": "low_trust_review"});
    behind_sqlite_writer(
        lock,
        f.store
            .stamp_run_execution_policy(f.company, f.agent, queued.id, &policy),
    )
    .unwrap();
    let snapshot = run(f.store.get_run_context_snapshot(queued.id))
        .unwrap()
        .unwrap();
    assert_eq!(snapshot["executionPolicy"], policy);
}

#[test]
fn sqlite_writer_contention_creates_decision_then_records_effect() {
    let (_scratch, f, writer) = contended_stores();
    let issue = run(f.issue(None, IssueStatus::Todo));
    let queued = run(f.enqueue(issue, None)).unwrap();
    let decision = Uuid::new_v4();
    let lock = run(writer.pool().begin_with("BEGIN IMMEDIATE")).unwrap();
    let created = behind_sqlite_writer(
        lock,
        f.store.create_decision(
            decision,
            f.company,
            None,
            f.agent,
            issue,
            queued.id,
            None,
            "Choose",
            "Decision body",
            &json!([{"id": "approve", "label": "Approve", "effects": []}]),
            None,
            "2999-01-01T00:00:00Z",
            None,
            "decision-spec-v1.fixture",
            &json!({}),
            "none",
            &json!({}),
            &[issue],
        ),
    )
    .unwrap();
    assert_eq!(created["id"], decision.to_string());

    let lock = run(writer.pool().begin_with("BEGIN IMMEDIATE")).unwrap();
    let effect = behind_sqlite_writer(
        lock,
        f.store.record_denied_decision_effect(
            decision,
            0,
            "assign_issue",
            issue,
            "denied",
            &json!({}),
            &json!({}),
        ),
    )
    .unwrap();
    assert_eq!(effect["status"], "failed");
}

#[test]
fn sqlite_writer_contention_waits_for_connection_to_enable_wal() {
    let (scratch, f, writer) = contended_stores();
    run(f.store.pool().close());
    run(writer.pool().close());
    let url = format!("sqlite://{}?mode=rwc", scratch.0.join("race.db").display());
    let raw = run(sqlx::any::AnyPoolOptions::new()
        .max_connections(1)
        .connect(&url))
    .unwrap();
    let journal: String =
        run(sqlx::query_scalar("PRAGMA journal_mode=DELETE").fetch_one(&raw)).unwrap();
    assert_eq!(journal, "delete");
    let lock = run(raw.begin_with("BEGIN IMMEDIATE")).unwrap();
    let connected = behind_sqlite_writer(lock, Store::connect(&url)).unwrap();
    let journal: String =
        run(sqlx::query_scalar("PRAGMA journal_mode").fetch_one(connected.pool())).unwrap();
    assert_eq!(journal, "wal");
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

async fn admitted_issue(f: &Fixture) -> (Uuid, HeartbeatRun) {
    let issue = f.issue(None, IssueStatus::Todo).await;
    let run = f.enqueue(issue, None).await.unwrap();
    let claimed = f.claim().await.unwrap();
    assert_eq!(claimed.id, run.id);
    f.store
        .checkout_issue(issue, f.agent, run.id)
        .await
        .unwrap();
    let (running, _) = f.store.admit_heartbeat_execution(&claimed).await.unwrap();
    assert_eq!(running.status, HeartbeatRunStatus::Running);
    (issue, running)
}

#[test]
fn ordinary_release_preserves_a_stopping_executor_checkout() {
    run(async {
        let f = Fixture::memory().await;
        let (issue, running) = admitted_issue(&f).await;
        let hold = f.hold(issue, TreeMode::Pause).await;
        f.release(issue, hold.hold.id).await;
        assert!(matches!(
            f.store.release_issue(issue, running.id).await,
            Err(StoreError::Conflict(message)) if message.contains("still shutting down")
        ));
        assert_eq!(
            f.store.get_issue(issue).await.unwrap().checkout_run_id,
            Some(running.id)
        );
        assert!(f.claim().await.is_none());
        f.store.force_release_issue(issue).await.unwrap();
        assert!(!f.store.get_issue(issue).await.unwrap().is_locked());
    });
}

#[test]
fn self_release_keeps_a_live_execution_fenced_until_settlement() {
    run(async {
        let f = Fixture::memory().await;
        let (issue, running) = admitted_issue(&f).await;
        f.store.release_issue(issue, running.id).await.unwrap();
        assert!(!f.store.get_issue(issue).await.unwrap().is_locked());
        assert!(!f.store.check_heartbeat_spawn(&running, None).await.unwrap());
        let next = f.enqueue(issue, Some("after-release")).await.unwrap();
        assert_ne!(next.id, running.id);
        assert!(f.claim().await.is_none());
        let conflict = f.store.checkout_issue(issue, f.agent, next.id).await;
        assert!(
            matches!(&conflict, Err(StoreError::Conflict(message))
                if message.contains("released by a run that is still finishing")),
            "{conflict:?}"
        );
        let checked_out = f
            .store
            .checkout_issue(issue, running.agent_id, running.id)
            .await
            .unwrap();
        assert_eq!(checked_out.checkout_run_id, Some(running.id));
        f.store.release_issue(issue, running.id).await.unwrap();
        let outcome = f
            .store
            .settle_heartbeat_execution(
                &running,
                HeartbeatRunStatus::Succeeded,
                &RunSettlement::default(),
            )
            .await
            .unwrap();
        assert_eq!(outcome.status, HeartbeatRunStatus::Succeeded);
        assert_eq!(f.claim().await.unwrap().id, next.id);
    });
}

#[test]
fn watchdog_distinguishes_an_expired_lease_from_an_unadmitted_claim() {
    run(async {
        let f = Fixture::memory().await;
        let (issue, leased) = admitted_issue(&f).await;
        sqlx::query("UPDATE heartbeat_runs SET tree_executor_lease_until = 0 WHERE id = ?")
            .bind(leased.id.to_string())
            .execute(f.store.pool())
            .await
            .unwrap();
        let other = f.issue(None, IssueStatus::Todo).await;
        let unadmitted = f.enqueue(other, None).await.unwrap();
        assert_eq!(f.claim().await.unwrap().id, unadmitted.id);
        sqlx::query("UPDATE heartbeat_runs SET started_at = ? WHERE id = ?")
            .bind(OLD_STAMP)
            .bind(unadmitted.id.to_string())
            .execute(f.store.pool())
            .await
            .unwrap();
        assert_eq!(f.store.reap_stuck_runs(3660).await.unwrap(), 2);
        assert!(!f.store.get_issue(issue).await.unwrap().is_locked());
        let leased = f.store.get_run(leased.id).await.unwrap();
        let unadmitted = f.store.get_run(unadmitted.id).await.unwrap();
        assert_eq!(leased.error.as_deref(), Some("execution lease expired"));
        assert_eq!(
            unadmitted.error.as_deref(),
            Some("orphaned: server restarted during run")
        );
    });
}

#[test]
fn direct_cancel_preserves_checkout_until_the_executor_acknowledges() {
    run(async {
        let f = Fixture::memory().await;
        let (issue, running) = admitted_issue(&f).await;
        f.store.cancel_run(running.id).await.unwrap();
        assert_eq!(
            f.store.get_issue(issue).await.unwrap().execution_run_id,
            Some(running.id)
        );
        f.store
            .settle_heartbeat_execution(
                &running,
                HeartbeatRunStatus::Cancelled,
                &RunSettlement::default(),
            )
            .await
            .unwrap();
        assert!(!f.store.get_issue(issue).await.unwrap().is_locked());
    });
}

#[test]
fn watchdog_keeps_a_renewed_lease_even_past_the_stale_cutoff() {
    run(async {
        let f = Fixture::memory().await;
        let (issue, running) = admitted_issue(&f).await;
        let previous: i64 = sqlx::query_scalar(
            "UPDATE heartbeat_runs SET started_at = ?, tree_executor_lease_until = \
             CAST(unixepoch('subsec') * 1000 AS BIGINT) + 5000 WHERE id = ? RETURNING tree_executor_lease_until",
        ).bind(OLD_STAMP).bind(running.id.to_string()).fetch_one(f.store.pool()).await.unwrap();
        assert!(f.store.renew_heartbeat_execution(&running).await.unwrap());
        let renewed: i64 =
            sqlx::query_scalar("SELECT tree_executor_lease_until FROM heartbeat_runs WHERE id = ?")
                .bind(running.id.to_string())
                .fetch_one(f.store.pool())
                .await
                .unwrap();
        assert!(renewed > previous);
        assert_eq!(f.store.reap_stuck_runs(1).await.unwrap(), 0);
        assert_eq!(
            f.store.get_run(running.id).await.unwrap().status,
            HeartbeatRunStatus::Running
        );
        assert_eq!(
            f.store.get_issue(issue).await.unwrap().checkout_run_id,
            Some(running.id)
        );
    });
}

#[test]
fn cancel_expires_and_scrubs_linked_secret_proposal() {
    run(async {
        let f = Fixture::memory().await;
        let issue = f.issue(None, IssueStatus::Todo).await;
        let origin = f.enqueue(issue, None).await.unwrap();
        let interaction = Uuid::new_v4();
        let proposal = Uuid::new_v4();
        let unrelated = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO issue_thread_interactions (id, company_id, issue_id, kind, payload, created_at, updated_at) \
             VALUES (?, ?, ?, 'request_confirmation', ?, ?, ?)",
        )
        .bind(interaction.to_string()).bind(f.company.to_string()).bind(issue.to_string())
        .bind(json!({"secretProposal": {"proposalId": proposal}}).to_string())
        .bind(STAMP).bind(STAMP).execute(f.store.pool()).await.unwrap();
        for (id, link) in [(proposal, Some(interaction.to_string())), (unrelated, None)] {
            sqlx::query(
                "INSERT INTO company_secret_proposals (id, company_id, kind, proposed_name, proposed_key, \
                 justification, value_ciphertext, proposed_by_agent_id, origin_run_id, interaction_id, \
                 expires_at, created_at, updated_at) \
                 VALUES (?, ?, 'secret', 'fixture/name', 'fixture/key', 'fixture', 'sealed test fixture', ?, ?, ?, ?, ?, ?)",
            )
            .bind(id.to_string()).bind(f.company.to_string()).bind(f.agent.to_string()).bind(origin.id.to_string())
            .bind(link).bind(STAMP).bind(STAMP).bind(STAMP).execute(f.store.pool()).await.unwrap();
        }
        f.hold(issue, TreeMode::Cancel).await;
        let status: String =
            sqlx::query_scalar("SELECT status FROM issue_thread_interactions WHERE id = ?")
                .bind(interaction.to_string())
                .fetch_one(f.store.pool())
                .await
                .unwrap();
        assert_eq!(status, "expired");
        let linked = f
            .store
            .get_secret_proposal(f.company, proposal)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(linked.status, "expired");
        assert!(linked.value_ciphertext.is_none());
        assert!(linked.ciphertext_scrubbed_at.is_some());
        let (agent_id, run_id, detail): (String, String, String) = sqlx::query_as(
            "SELECT agent_id, run_id, details FROM activity_log \
             WHERE company_id = ? AND entity_id = ? AND action = 'secret.proposal.expired'",
        )
        .bind(f.company.to_string())
        .bind(proposal.to_string())
        .fetch_optional(f.store.pool())
        .await
        .unwrap()
        .expect("linked proposal expiry must be audited within tree cancel");
        assert_eq!(agent_id, f.agent.to_string());
        assert_eq!(run_id, origin.id.to_string());
        let detail: serde_json::Value = serde_json::from_str(&detail).unwrap();
        assert_eq!(detail["ciphertextScrubbed"], true);
        assert_eq!(detail["interactionId"], json!(interaction));
        assert_eq!(
            f.store
                .get_secret_proposal(f.company, unrelated)
                .await
                .unwrap()
                .unwrap()
                .status,
            "pending"
        );
    });
}

#[test]
fn owed_resume_follows_the_blocking_hold_after_two_moves() {
    run(async {
        let f = Fixture::memory().await;
        let a = f.issue(None, IssueStatus::Backlog).await;
        let b = f.issue(None, IssueStatus::Backlog).await;
        let outside = f.issue(None, IssueStatus::Backlog).await;
        let issue = f.issue(Some(a), IssueStatus::Todo).await;
        let interrupted = f.enqueue(issue, None).await.unwrap();
        sqlx::query("UPDATE heartbeat_runs SET created_at = ? WHERE id = ?")
            .bind(OLD_STAMP)
            .bind(interrupted.id.to_string())
            .execute(f.store.pool())
            .await
            .unwrap();
        let first = f.hold(a, TreeMode::Pause).await;
        let second = f.hold(b, TreeMode::Pause).await;
        f.move_issue(issue, b).await;
        f.release(a, first.hold.id).await;
        assert_eq!(f.queue_count(issue).await, 0);
        let comment = f
            .store
            .create_comment(
                f.company,
                issue,
                None,
                Some(ACTOR),
                None,
                "Reply to this",
                None,
                None,
            )
            .await
            .unwrap();
        let reply = f.store.enqueue_wakeup(
            f.company, f.agent, Some(issue), "automation", Some("system"),
            &json!({"issueId": issue, "commentId": comment, "wakeReason": "issue_commented", "source": "issue.comment"}),
            None, Some("user"), Some(ACTOR),
        ).await.unwrap();
        let claimed = f.claim().await.unwrap();
        assert_eq!(claimed.id, reply.id);
        f.store
            .checkout_issue(issue, f.agent, reply.id)
            .await
            .unwrap();
        let (_, comment) = f.store.admit_heartbeat_execution(&claimed).await.unwrap();
        assert_eq!(comment.unwrap().body, "Reply to this");
        f.store
            .settle_heartbeat_execution(
                &claimed,
                HeartbeatRunStatus::Succeeded,
                &Default::default(),
            )
            .await
            .unwrap();
        f.move_issue(issue, outside).await;
        f.release(b, second.hold.id).await;
        assert_eq!(
            f.queue_count(issue).await,
            1,
            "resume owed under the first hold must survive"
        );
        let paid: Option<String> =
            sqlx::query_scalar("SELECT tree_pause_resumed_at FROM heartbeat_runs WHERE id = ?")
                .bind(interrupted.id.to_string())
                .fetch_one(f.store.pool())
                .await
                .unwrap();
        assert!(paid.is_some());
        assert_eq!(f.claim().await.unwrap().issue_id, Some(issue));
        assert!(f.claim().await.is_none());
    });
}

#[test]
fn preview_lists_live_pause_ancestry_for_a_new_descendant() {
    run(async {
        let f = Fixture::memory().await;
        let root = f.issue(None, IssueStatus::Backlog).await;
        let hold = f.hold(root, TreeMode::Pause).await;
        let new = f.issue(Some(root), IssueStatus::Todo).await;
        let preview = f
            .store
            .preview_issue_tree_control(f.company, root, TreeMode::Pause, None, &board())
            .await
            .unwrap();
        let child = preview.issues.iter().find(|issue| issue.id == new).unwrap();
        assert_eq!(child.active_hold_ids, vec![hold.hold.id]);
        assert_eq!(child.skip_reason, Some("already_held"));
        assert_eq!(
            f.store
                .active_issue_tree_pause(f.company, new)
                .await
                .unwrap()
                .unwrap()
                .hold_id,
            hold.hold.id
        );
    });
}

#[test]
fn preview_ignores_snapshot_pause_for_a_member_that_moved_out() {
    run(async {
        let f = Fixture::memory().await;
        let old = f.issue(None, IssueStatus::Backlog).await;
        let outside = f.issue(None, IssueStatus::Backlog).await;
        let member = f.issue(Some(old), IssueStatus::Todo).await;
        f.hold(old, TreeMode::Pause).await;
        f.move_issue(member, outside).await;
        assert!(
            f.store
                .active_issue_tree_pause(f.company, member)
                .await
                .unwrap()
                .is_none()
        );
        let preview = f
            .store
            .preview_issue_tree_control(f.company, member, TreeMode::Pause, None, &board())
            .await
            .unwrap();
        assert!(preview.issues[0].active_hold_ids.is_empty());
        assert!(!preview.issues[0].skipped);
        assert!(!f.hold(member, TreeMode::Pause).await.preview.issues[0].skipped);
    });
}

#[test]
fn preview_resume_only_counts_pauses_rooted_in_the_requested_subtree() {
    run(async {
        let f = Fixture::memory().await;
        let ancestor = f.issue(None, IssueStatus::Backlog).await;
        let root = f.issue(Some(ancestor), IssueStatus::Todo).await;
        let outside = f.hold(ancestor, TreeMode::Pause).await;
        let preview = f
            .store
            .preview_issue_tree_control(f.company, root, TreeMode::Resume, None, &board())
            .await
            .unwrap();
        assert_eq!(preview.issues[0].active_hold_ids, vec![outside.hold.id]);
        assert_eq!(preview.issues[0].skip_reason, Some("not_held"));
        let resumed = f.hold(root, TreeMode::Resume).await;
        assert_eq!(resumed.resumed_pause_hold_ids, Some(vec![]));
        assert_eq!(
            resumed.preview.issues[0].skip_reason,
            preview.issues[0].skip_reason
        );
        assert_eq!(
            f.store
                .active_issue_tree_pause(f.company, root)
                .await
                .unwrap()
                .unwrap()
                .hold_id,
            outside.hold.id
        );
        let local = f.hold(root, TreeMode::Pause).await;
        let backlog = f.issue(Some(root), IssueStatus::Backlog).await;
        let preview = f
            .store
            .preview_issue_tree_control(f.company, root, TreeMode::Resume, None, &board())
            .await
            .unwrap();
        let resumed = f.hold(root, TreeMode::Resume).await;
        assert_eq!(resumed.resumed_pause_hold_ids, Some(vec![local.hold.id]));
        for preview in [&preview, &resumed.preview] {
            assert!(
                preview.affected_agents.is_empty(),
                "outside pause prevents wakes"
            );
            assert!(
                preview
                    .warnings
                    .iter()
                    .all(|warning| warning.code != "resume_tasks_remain_idle"),
                "outside pause prevents unpausing: {:?}",
                preview.warnings
            );
        }
        assert_eq!(
            f.store
                .active_issue_tree_pause(f.company, backlog)
                .await
                .unwrap()
                .unwrap()
                .hold_id,
            outside.hold.id
        );
        assert_eq!(f.queue_count(root).await, 0);
    });
}

#[test]
fn replay_and_run_owner_queries_use_scoped_indexes() {
    use sqlx::Row;
    run(async {
        let f = Fixture::memory().await;
        let settlement = include_str!("../src/lib.rs")
            .split_once("UPDATE agent_wakeup_requests SET status = ?, finished_at = ?, error = COALESCE(?, error), updated_at = ?")
            .and_then(|(_, tail)| tail.split_once('"'))
            .map(|(sql, _)| sql.replace("\\", ""))
            .unwrap();
        let settlement = format!(
            "UPDATE agent_wakeup_requests SET status = ?, finished_at = ?, error = COALESCE(?, error), updated_at = ?{settlement}"
        );
        let plans = [
            (
                settlement.as_str(),
                &[
                    "agent_wakeup_requests_company_run_idx (company_id=? AND run_id=?)",
                    "sqlite_autoindex_agent_wakeup_requests_1 (id=?)",
                ][..],
            ),
            (
                "SELECT id FROM heartbeat_runs WHERE company_id = 'company' AND issue_id = 'issue' ORDER BY created_at DESC, id DESC LIMIT 1",
                &["heartbeat_runs_tree_issue_latest_idx"][..],
            ),
            (
                "SELECT id FROM heartbeat_runs WHERE company_id = 'company' AND issue_id IS NULL AND scope_kind = 'issue' AND created_at >= '2026' ORDER BY created_at DESC, id DESC",
                &["heartbeat_runs_tree_legacy_latest_idx"],
            ),
            (
                "SELECT id, created_at FROM issues WHERE company_id = 'company' AND execution_run_id = 'run' \
              UNION ALL SELECT id, created_at FROM issues WHERE company_id = 'company' AND checkout_run_id = 'run' \
              ORDER BY created_at ASC, id ASC LIMIT 1",
                &[
                    "issues_tree_checkout_owner_idx",
                    "issues_tree_execution_owner_idx",
                ],
            ),
            (
                "UPDATE issues SET checkout_run_id = NULL, execution_run_id = NULL, execution_locked_at = NULL, updated_at = '2026' \
              WHERE id IN (SELECT id FROM issues WHERE company_id = 'company' AND checkout_run_id = 'run' \
                           UNION ALL SELECT id FROM issues WHERE company_id = 'company' AND execution_run_id = 'run') \
              AND EXISTS (SELECT 1 FROM heartbeat_runs r WHERE r.id = 'run' AND r.company_id = 'company' \
                          AND r.status NOT IN ('queued', 'running', 'scheduled_retry') AND r.tree_executor_boot_id IS NULL)",
                &[
                    "issues_tree_checkout_owner_idx",
                    "issues_tree_execution_owner_idx",
                ],
            ),
        ];
        let mut failures = Vec::new();
        for (query, indexes) in plans {
            let plan: Vec<String> =
                sqlx::query(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {query}")))
                    .fetch_all(f.store.pool())
                    .await
                    .unwrap()
                    .iter()
                    .map(|row| row.get("detail"))
                    .collect();
            println!("{plan:?}");
            if !indexes
                .iter()
                .all(|index| plan.iter().any(|step| step.contains(index)))
                || plan.iter().any(|step| step.contains("TEMP B-TREE"))
            {
                failures.push(plan);
            }
        }
        assert!(
            failures.is_empty(),
            "unindexed writer-lock work: {failures:?}"
        );
    });
}

#[test]
fn migration_0059_primary_keys_reject_null_ids() {
    run(async {
        let f = Fixture::memory().await;
        for pragma in [
            "PRAGMA table_info(issue_tree_holds)",
            "PRAGMA table_info(issue_tree_hold_members)",
        ] {
            use sqlx::Row;
            let rows = sqlx::query(pragma).fetch_all(f.store.pool()).await.unwrap();
            let id = rows
                .iter()
                .find(|row| row.get::<String, _>("name") == "id")
                .unwrap();
            assert_eq!(
                (id.get::<i64, _>("notnull"), id.get::<i64, _>("pk")),
                (1, 1),
                "{pragma}"
            );
        }
    });
}

#[test]
fn a_terminal_run_cannot_reacquire_a_token() {
    run(async {
        let f = Fixture::memory().await;
        let issue = f.issue(None, IssueStatus::Todo).await;
        let queued = f.enqueue(issue, None).await.unwrap();
        f.hold(issue, TreeMode::Pause).await;
        let write = f
            .store
            .set_run_token(
                queued.id,
                "test-token-hash",
                time::OffsetDateTime::now_utc(),
            )
            .await;
        assert!(
            write.is_err(),
            "a paused run cannot receive a newly minted token"
        );
        assert!(
            f.store
                .get_run_token_row(queued.id)
                .await
                .unwrap()
                .is_none()
        );
    });
}

#[test]
fn cancelling_unclaimed_wake_does_not_diagnose_an_active_pause() {
    run(async {
        let f = Fixture::memory().await;
        let issue = f.issue(None, IssueStatus::Todo).await;
        let wake = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO agent_wakeup_requests (id, company_id, agent_id, source, status, payload, requested_at, created_at, updated_at) \
             VALUES (?, ?, ?, 'assignment', 'deferred_issue_execution', ?, ?, ?, ?)",
        )
        .bind(wake.to_string()).bind(f.company.to_string()).bind(f.agent.to_string())
        .bind(json!({"issueId": issue}).to_string()).bind(STAMP).bind(STAMP).bind(STAMP)
        .execute(f.store.pool()).await.unwrap();
        f.hold(issue, TreeMode::Cancel).await;
        let diagnostics = f
            .store
            .get_wake_diagnostics(f.company, issue, OLD_STAMP)
            .await
            .unwrap();
        assert!(
            !diagnostics["wakes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|wake| wake["action"] == "issue.tree_hold_wakeup_deferred"),
            "{diagnostics}"
        );
        let status: String =
            sqlx::query_scalar("SELECT status FROM agent_wakeup_requests WHERE id = ?")
                .bind(wake.to_string())
                .fetch_one(f.store.pool())
                .await
                .unwrap();
        assert_eq!(status, "cancelled");
    });
}

#[test]
fn legacy_queued_run_waits_for_stopping_checkout() {
    run(async {
        let f = Fixture::memory().await;
        let (issue, running) = admitted_issue(&f).await;
        f.store.cancel_run(running.id).await.unwrap();
        let queued = f.enqueue(issue, Some("legacy")).await.unwrap();
        sqlx::query("UPDATE heartbeat_runs SET issue_id = NULL WHERE id = ?")
            .bind(queued.id.to_string())
            .execute(f.store.pool())
            .await
            .unwrap();
        assert!(
            f.claim().await.is_none(),
            "claimed snapshot-only issue behind a stopping executor"
        );
        assert_eq!(
            f.store.get_run(queued.id).await.unwrap().status,
            HeartbeatRunStatus::Queued
        );
        f.store
            .settle_heartbeat_execution(
                &running,
                HeartbeatRunStatus::Cancelled,
                &RunSettlement::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            f.claim().await.map(|r| (r.id, r.issue_id)),
            Some((queued.id, Some(issue)))
        );
    });
}

#[test]
fn releasing_pause_queues_the_replacement_while_reply_runs() {
    run(async {
        let f = Fixture::memory().await;
        let (issue, interrupted) = admitted_issue(&f).await;
        let hold = f.hold(issue, TreeMode::Pause).await;
        f.store
            .settle_heartbeat_execution(
                &interrupted,
                HeartbeatRunStatus::Cancelled,
                &RunSettlement::default(),
            )
            .await
            .unwrap();
        let comment = f
            .store
            .create_comment(
                f.company,
                issue,
                None,
                Some(ACTOR),
                None,
                "A narrowly scoped reply",
                None,
                None,
            )
            .await
            .unwrap();
        let reply = f.store.enqueue_wakeup(
            f.company, f.agent, Some(issue), "automation", Some("system"),
            &json!({"issueId": issue, "commentId": comment, "wakeReason": "issue_commented", "source": "issue.comment"}),
            None, Some("user"), Some(ACTOR),
        ).await.unwrap();
        let claimed = f.claim().await.unwrap();
        assert_eq!(claimed.id, reply.id);
        f.store
            .checkout_issue(issue, f.agent, reply.id)
            .await
            .unwrap();
        let (reply, comment) = f.store.admit_heartbeat_execution(&claimed).await.unwrap();
        assert!(comment.is_some());

        f.release(issue, hold.hold.id).await;
        assert_eq!(
            f.queue_count(issue).await,
            1,
            "release stranded the ordinary resume obligation"
        );
        assert!(f.claim().await.is_none(), "reply still owns checkout");
        f.store
            .settle_heartbeat_execution(
                &reply,
                HeartbeatRunStatus::Succeeded,
                &RunSettlement::default(),
            )
            .await
            .unwrap();
        assert_eq!(f.claim().await.unwrap().issue_id, Some(issue));
        assert!(f.claim().await.is_none());
    });
}

/// A reply that is stopped because its author may not open the task does
/// not settle the work the pause still owes (W2-17 D82).
#[test]
fn a_reply_stopped_for_lack_of_access_keeps_the_owed_resume() {
    run(async {
        let f = Fixture::memory().await;
        let (issue, interrupted) = admitted_issue(&f).await;
        let hold = f.hold(issue, TreeMode::Pause).await;
        let done = RunSettlement::default();
        f.store
            .settle_heartbeat_execution(&interrupted, HeartbeatRunStatus::Cancelled, &done)
            .await
            .unwrap();
        let (guest, text) = (Some("guest"), "A reply from outside");
        let comment = f
            .store
            .create_comment(f.company, issue, None, guest, None, text, None, None)
            .await
            .unwrap();
        let payload = json!({
            "issueId": issue, "commentId": comment,
            "wakeReason": "issue_commented", "source": "issue.comment",
        });
        let (agent, on) = (f.agent, Some(issue));
        let reply = f
            .store
            .enqueue_wakeup(
                f.company,
                agent,
                on,
                "automation",
                None,
                &payload,
                None,
                Some("user"),
                guest,
            )
            .await
            .unwrap();
        sqlx::query(
            "UPDATE issues SET visibility = 'private', privacy_root_issue_id = id WHERE id = ?",
        )
        .bind(issue.to_string())
        .execute(f.store.pool())
        .await
        .unwrap();
        assert!(f.claim().await.is_none());
        let stopped = f.store.get_run(reply.id).await.unwrap();
        assert_eq!(stopped.status, HeartbeatRunStatus::Cancelled);
        let code: Option<String> =
            sqlx::query_scalar("SELECT error_code FROM heartbeat_runs WHERE id = ?")
                .bind(reply.id.to_string())
                .fetch_one(f.store.pool())
                .await
                .unwrap();
        assert_eq!(code.as_deref(), Some("issue_access_lost"));

        f.release(issue, hold.hold.id).await;
        assert_eq!(f.queue_count(issue).await, 1);
        assert_eq!(f.claim().await.unwrap().issue_id, Some(issue));
    });
}

#[test]
fn expired_unrecorded_execution_is_released_once_across_pools() {
    let scratch =
        ScratchDb(std::env::temp_dir().join(format!("paperclip-phase44-{}", Uuid::new_v4())));
    std::fs::create_dir(&scratch.0).unwrap();
    let url = format!("sqlite://{}?mode=rwc", scratch.0.join("race.db").display());
    let (f, issue, admitted) = run(async {
        let f = Fixture::new(Store::connect(&url).await.unwrap(), "TREE").await;
        let (issue, admitted) = admitted_issue(&f).await;
        let hold = f.hold(issue, TreeMode::Pause).await;
        f.release(issue, hold.hold.id).await;
        sqlx::query("UPDATE heartbeat_runs SET tree_executor_lease_until = 0 WHERE id = ?")
            .bind(admitted.id.to_string())
            .execute(f.store.pool())
            .await
            .unwrap();
        (f, issue, admitted)
    });
    let second = run(Store::connect(&url)).unwrap();
    let start = Barrier::new(2);
    let total = std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            start.wait();
            run(second.reap_stuck_runs(3660)).unwrap()
        });
        start.wait();
        run(f.store.reap_stuck_runs(3660)).unwrap() + worker.join().unwrap()
    });
    assert_eq!(
        total, 1,
        "an abandoned execution without a recorded group must release exactly once"
    );
    assert_eq!(run(f.claim()).unwrap().issue_id, Some(issue));
    assert!(run(f.claim()).is_none());
    assert!(matches!(
        run(f.store.settle_heartbeat_execution(
            &admitted,
            HeartbeatRunStatus::Succeeded,
            &RunSettlement::default()
        )),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(
        run(f.store.get_run(admitted.id)).unwrap().status,
        HeartbeatRunStatus::Cancelled
    );
}

#[cfg(target_os = "linux")]
#[test]
fn watchdog_keeps_same_scope_live_group_but_releases_zombie_only_group() {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    run(async {
        let f = Fixture::memory().await;
        let (issue, execution) = admitted_issue(&f).await;
        let mut child = Command::new("/bin/sh")
            .args(["-c", "read -r command"])
            .process_group(0)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        assert!(
            f.store
                .record_heartbeat_process(&execution, child.id())
                .await
                .unwrap()
        );
        f.store.cancel_run(execution.id).await.unwrap();
        sqlx::query("UPDATE heartbeat_runs SET tree_executor_lease_until = 0 WHERE id = ?")
            .bind(execution.id.to_string())
            .execute(f.store.pool())
            .await
            .unwrap();
        assert_eq!(
            f.store.reap_stuck_runs(3660).await.unwrap(),
            0,
            "the still-live group must retain checkout"
        );
        assert_eq!(
            f.store.get_issue(issue).await.unwrap().checkout_run_id,
            Some(execution.id)
        );
        drop(child.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        let stat = format!("/proc/{}/stat", child.id());
        while !std::fs::read_to_string(&stat)
            .unwrap()
            .rsplit_once(')')
            .unwrap()
            .1
            .trim_start()
            .starts_with('Z')
        {
            assert!(Instant::now() < deadline, "fixture did not become a zombie");
            std::thread::sleep(Duration::from_millis(10));
        }
        let recovered = f.store.reap_stuck_runs(3660).await.unwrap();
        child.wait().unwrap();
        assert_eq!(recovered, 1, "zombie-only group must not pin checkout");
        assert!(!f.store.get_issue(issue).await.unwrap().is_locked());
    });
}

#[cfg(target_os = "linux")]
#[test]
fn watchdog_recovers_after_group_leader_exits_with_a_live_helper() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    run(async {
        let f = Fixture::memory().await;
        let (issue, execution) = admitted_issue(&f).await;
        let mut leader = Command::new("/bin/sh")
            .args(["-c", "sleep 8 & echo $!; read -r command"])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut helper = String::new();
        BufReader::new(leader.stdout.take().unwrap())
            .read_line(&mut helper)
            .unwrap();
        assert!(
            f.store
                .record_heartbeat_process(&execution, leader.id())
                .await
                .unwrap()
        );
        drop(leader.stdin.take());
        leader.wait().unwrap();
        let helper_stat = format!("/proc/{}/stat", helper.trim());
        let state = std::fs::read_to_string(helper_stat).unwrap();
        assert!(
            !state
                .rsplit_once(')')
                .unwrap()
                .1
                .trim_start()
                .starts_with('Z')
        );
        sqlx::query("UPDATE heartbeat_runs SET tree_executor_lease_until = 0 WHERE id = ?")
            .bind(execution.id.to_string())
            .execute(f.store.pool())
            .await
            .unwrap();
        assert_eq!(f.store.reap_stuck_runs(3660).await.unwrap(), 1);
        assert_eq!(f.store.reap_stuck_runs(3660).await.unwrap(), 0);
        assert!(!f.store.get_issue(issue).await.unwrap().is_locked());
    });
}

#[cfg(target_os = "linux")]
#[test]
fn watchdog_recovers_a_group_from_another_scope() {
    watchdog_recovers_mismatched_process_identity("tree_executor_scope = 'another-scope'");
}

#[cfg(target_os = "linux")]
#[test]
fn watchdog_recovers_a_live_group_with_a_different_start_time() {
    watchdog_recovers_mismatched_process_identity("tree_executor_group_start_time = -1");
}

#[cfg(target_os = "linux")]
fn watchdog_recovers_mismatched_process_identity(mismatch: &'static str) {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    run(async {
        let f = Fixture::memory().await;
        let (issue, execution) = admitted_issue(&f).await;
        let mut leader = Command::new("/bin/sh")
            .args(["-c", "read -r command"])
            .process_group(0)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        assert!(
            f.store
                .record_heartbeat_process(&execution, leader.id())
                .await
                .unwrap()
        );
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE heartbeat_runs SET {mismatch}, tree_executor_lease_until = 0 WHERE id = ?",
        )))
        .bind(execution.id.to_string())
        .execute(f.store.pool())
        .await
        .unwrap();
        let recovered = f.store.reap_stuck_runs(3660).await.unwrap();
        let still_running = leader.try_wait().unwrap().is_none();
        drop(leader.stdin.take());
        leader.wait().unwrap();
        assert!(still_running);
        assert_eq!(recovered, 1);
        assert!(!f.store.get_issue(issue).await.unwrap().is_locked());
    });
}

#[test]
fn a_routine_under_a_paused_task_starts_once_that_goes_on() {
    use paperclip_db::IssueCreator;
    use paperclip_db::resource_visibility::ReadScope;
    use paperclip_db::routine_dispatch::{RoutineDispatch, RoutineSource};
    run(async {
        let f = Fixture::memory().await;
        let root = f.issue(None, IssueStatus::Todo).await;
        let routine = f
            .store
            .create_routine(
                f.company,
                "Look",
                None,
                None,
                Some(f.agent),
                IssuePriority::Medium,
            )
            .await
            .unwrap();
        let id: Uuid = routine["id"].as_str().unwrap().parse().unwrap();
        sqlx::query("UPDATE routines SET parent_issue_id = ? WHERE id = ?")
            .bind(root.to_string())
            .bind(id.to_string())
            .execute(f.store.pool())
            .await
            .unwrap();
        let hold = f.hold(root, TreeMode::Pause).await;
        let by = IssueCreator::default();
        let request = RoutineDispatch {
            company_id: f.company,
            routine_id: id,
            trigger_id: None,
            source: RoutineSource::Manual,
            payload: None,
            variables: None,
            assignee_agent_id: None,
            project_id: None,
            scope: &ReadScope::System,
            idempotency_key: None,
            reject_replay: false,
            by: &by,
            from_run: None,
            note: None,
        };
        let first = f.store.dispatch_routine(&request).await.unwrap();
        assert_eq!(first.status, "issue_created");
        assert_eq!(f.queue_count(first.issue_id).await, 0);
        // It still counts as the task that is being worked on.
        let second = f.store.dispatch_routine(&request).await.unwrap();
        assert_eq!(second.status, "coalesced");
        assert_eq!(second.issue_id, first.issue_id);
        f.release(root, hold.hold.id).await;
        assert_eq!(f.queue_count(first.issue_id).await, 1);
        assert_eq!(f.claim().await.unwrap().issue_id, Some(first.issue_id));
        // For the routine, as if it had never waited.
        let named: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM agent_wakeup_requests w JOIN issues i \
             ON i.id = json_extract(w.payload, '$.issueId') WHERE i.id = ? \
             AND json_extract(w.payload, '$.routineId') = i.origin_id \
             AND json_extract(w.payload, '$.routineRunId') = i.origin_run_id",
        )
        .bind(first.issue_id.to_string())
        .fetch_one(f.store.pool())
        .await
        .unwrap();
        assert_eq!(named, 1);
    });
}
