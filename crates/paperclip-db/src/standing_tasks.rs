//! Tasks that agents have but nobody works on any more (P98; TS
//! `services/recovery/assigned-work-invariant.ts` and
//! `assigned-work-sweep.ts`).
//!
//! An open task of an agent has a run, or something that will start one, or it
//! waits for somebody. One that has nothing of that stands still. Its agent
//! goes on with it some times, and then a person is asked.

use paperclip_domain::now;
use serde_json::json;
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::budgets;
use super::outside_agents::starts_on;
use super::resource_visibility::{ReadScope, issue_read_condition};
use super::run_retries::USED_BUDGET;
use super::task_moves::TOOK_ITS_PLACE;
use super::tree_control::active_pause;
use super::{
    Store, StoreError, StoreResult, UpsertIssueRecoveryAction, WakeAdmission, WakeupInput,
    fmt_time, opt_text, opt_uuid, parse_uuid, text,
};

/// What is filed on a task each time.
pub const CONTINUED: &str = "issue.assigned_work_continued";
const ASKED: &str = "issue.recovery_action_opened";
const SETTLED: &str = "issue.recovery_action_resolved";
/// Of what a person is asked in the end.
const CAUSE: &str = "stranded_assigned_issue";
/// Something else can be about to start a run after one ended, or after
/// something changed.
const GRACE: Duration = Duration::seconds(90);
/// What nobody touched for longer than this is not taken up by itself.
const OLD: Duration = Duration::days(7);
/// So often a task goes on without a person.
pub const MOST_TIMES: usize = 5;
/// The least minutes after each time.
const WAITS: [i64; MOST_TIMES] = [2, 4, 8, 15, 15];
/// So many tasks are looked at at once.
pub const MOST_TASKS: i64 = 2_000;

/// How it is with an open task of an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// A run works on it or is about to.
    Live,
    /// Something will start a run.
    Pending(&'static str),
    /// It is somebody else's move.
    Waiting(&'static str),
    /// It is too early to say.
    Settling,
    /// Nobody touched it for long.
    Old,
    Stuck(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandingTask {
    pub id: Uuid,
    pub company: Uuid,
    pub identifier: Option<String>,
    pub status: String,
    pub agent: Uuid,
    project: Option<Uuid>,
    last_run: Option<Uuid>,
    /// When something last happened to it.
    touched: String,
    pub standing: Standing,
}

/// What came of a task that stood still.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Continued {
    Yes,
    /// A person is asked from now on.
    Asked,
    /// It went on a short time ago.
    Later,
    /// It does not stand still any more.
    No,
}

const LIVE: &str = "live";
const NONE: &str = "";
/// The last run took as many turns as it may, and its agent is set up not to
/// go on by itself after that.
const OUT_OF_TURNS: &str = "turns_used_up";
/// The words that the statement below answers with.
const PENDING: [&str; 6] = [
    "scheduled_retry",
    "queued_wake",
    "pending_handoff",
    "scheduled_monitor",
    "routine",
    "watchdog",
];
const WAITING: [&str; 8] = [
    "question",
    "approval",
    "board_confirmation",
    "dependency",
    "company_paused",
    "agent_paused",
    "conversation",
    "user_stop",
];
const DECLARED: &str = "assignee_declared_block";

/// Runs that ended before they did anything, for a reason that can be over by
/// now. All others that were cancelled were stopped by somebody.
const NOBODY_STOPPED: &str = "(COALESCE(r.error, '') IN ('agent not runnable', \
       'company_not_active', 'checkout_conflict', 'interrupted by server shutdown') \
     OR COALESCE(r.error_code, '') IN ('queued_comment_discarded', 'superseded_by_run', \
       'server_shutdown_interrupted', 'process_lost', 'agent_not_invokable', \
       'issue_dependencies_blocked', 'issue_set_aside', 'issue_not_in_progress', \
       'issue_reassigned', 'issue_terminal_status', 'provider_limit_wait', \
       'budget_reserved'))";

/// What a person does to a task, as filed. It names what counts and not what
/// does not, since the web app files much that people only look at.
pub(super) const PERSONS_ACTS: &str = "('issue.created', 'channel.post_created', 'issue.updated', 'issue.assigned', \
     'issue.reassigned', 'issue.released', 'issue.admin_force_release', 'issue.handed_off', \
     'issue.comment_added', 'issue.child_created', 'issue.visibility_changed', \
     'issue.kv_labels_updated', 'issue.blockers_updated', 'issue.blockers_resolved', \
     'issue.blockers_restored', 'issue.approval_linked', 'issue.approval_unlinked', \
     'issue.attachment_added', 'issue.document_created', 'issue.document_updated', \
     'issue.document_restored', 'issue.document_annotation_comment_added', \
     'issue.document_annotation_thread_created', 'issue.document_annotation_thread_reopened', \
     'issue.document_annotation_thread_resolved', 'issue.thread_interaction_accepted', \
     'issue.thread_interaction_answered', 'issue.thread_interaction_rejected', \
     'issue.thread_interaction_cancelled', 'issue.thread_interaction_dismissed', \
     'issue.thread_interaction_skipped', 'issue.thread_interaction_withdrawn', \
     'issue.comment_deleted', 'issue.queued_comment_discarded', \
     'issue.queued_comments_reordered', 'issue.attachment_removed', 'issue.document_deleted', \
     'issue.thread_interaction_item_verdicts_submitted', \
     'issue.connection_intent_connected', 'issue.connection_intent_declined', \
     'issue.recovery_action_resolved', 'issue.retry_requested', \
     'issue.scheduled_retry_retry_now', 'issue.stalled_review_decided', \
     'issue.monitor_scheduled', 'issue.monitor_cleared', 'issue.watchdog_created', \
     'issue.watchdog_updated', 'issue.watchdog_removed', 'issue.tree_hold_created', \
     'issue.tree_hold_released', 'issue.queued_comment_edited', 'issue.queued_comment_steered', \
     'issue.queued_comments_interrupted', 'issue.accepted_plan_decomposition_updated', \
     'issue.workspace.selection_requested', \
     'issue.low_trust_output_promoted')";

/// The open tasks of agents as `i`, as it is at that time. The conditions go
/// from what is sure to what is guessed. Takes nothing.
fn columns(at: OffsetDateTime) -> String {
    let at = fmt_time(at);
    format!(
        "WITH woken AS (SELECT DISTINCT w.company_id, \
             CAST(json_extract(w.payload, '$.issueId') AS TEXT) AS id \
           FROM agent_wakeup_requests w WHERE w.status IN ('queued', 'deferred_issue_execution')), \
         edge AS (SELECT l.company_id, l.related_issue_id AS id, \
             MAX(CASE WHEN b.status <> 'done' THEN 1 ELSE 0 END) AS waits, \
             MAX(COALESCE(b.completed_at, b.cancelled_at)) AS over \
           FROM issue_relations l JOIN issues b ON b.id = l.issue_id \
             AND b.company_id = l.company_id \
           WHERE l.type = 'blocks' GROUP BY l.company_id, l.related_issue_id), \
         open_task AS (SELECT i.*, (SELECT r.id FROM heartbeat_runs r \
             WHERE r.company_id = i.company_id AND r.issue_id = i.id AND NOT {TOOK_ITS_PLACE} \
             ORDER BY r.created_at DESC, r.id DESC LIMIT 1) AS last_run \
           FROM issues i WHERE i.status IN ('todo', 'in_progress', 'blocked') \
             AND i.assignee_agent_id IS NOT NULL AND i.assignee_user_id IS NULL \
             AND i.hidden_at IS NULL AND i.harness_kind IS NULL) \
         SELECT i.id, i.company_id, i.identifier, i.status, i.assignee_agent_id, i.project_id, \
           i.last_run, r.status AS last_status, \
           MAX(i.created_at, i.updated_at, COALESCE(r.finished_at, ''), \
             COALESCE(e.over, '')) AS touched, \
           CASE \
             WHEN i.claim_token_hash IS NOT NULL OR EXISTS (SELECT 1 FROM heartbeat_runs h \
               WHERE h.issue_id = i.id AND h.status IN ('queued', 'running')) \
               OR EXISTS (SELECT 1 FROM heartbeat_runs h \
                 WHERE h.id IN (i.checkout_run_id, i.execution_run_id) \
                   AND h.status IN ('queued', 'running')) THEN '{LIVE}' \
             WHEN EXISTS (SELECT 1 FROM heartbeat_runs h WHERE h.issue_id = i.id \
               AND h.status = 'scheduled_retry') THEN 'scheduled_retry' \
             WHEN EXISTS (SELECT 1 FROM woken WHERE woken.company_id = i.company_id \
               AND woken.id = i.id) THEN 'queued_wake' \
             WHEN EXISTS (SELECT 1 FROM case_handoffs h WHERE h.issue_id = i.id \
               AND h.state IN ('awaiting_release', 'pending_dispatch', 'awaiting_completion')) \
               THEN 'pending_handoff' \
             WHEN EXISTS (SELECT 1 FROM task_monitors m WHERE m.issue_id = i.id \
               AND m.next_check_at IS NOT NULL) THEN 'scheduled_monitor' \
             WHEN COALESCE(i.origin_kind, '') = 'routine_execution' THEN 'routine' \
             WHEN COALESCE(i.origin_kind, '') = 'task_watchdog' THEN 'watchdog' \
             WHEN EXISTS (SELECT 1 FROM issue_thread_interactions q \
               WHERE q.company_id = i.company_id AND q.issue_id = i.id \
                 AND q.status = 'pending' AND q.kind NOT IN ('suggest_routine', \
                   'propose_responsibility_bar', 'propose_automation', \
                   'propose_dashboard_changes')) \
               OR EXISTS (SELECT 1 FROM decisions d WHERE d.company_id = i.company_id \
                 AND d.origin_issue_id = i.id AND d.status = 'open' AND d.expires_at > '{at}' \
                 AND d.continuation_policy = 'wake_origin_agent') THEN 'question' \
             WHEN EXISTS (SELECT 1 FROM issue_approvals l JOIN approvals a \
               ON a.id = l.approval_id WHERE l.company_id = i.company_id AND l.issue_id = i.id \
                 AND a.status IN ('pending', 'revision_requested')) THEN 'approval' \
             WHEN EXISTS (SELECT 1 FROM issue_recovery_actions m \
               WHERE m.company_id = i.company_id AND m.source_issue_id = i.id \
                 AND m.status IN ('active', 'escalated')) THEN 'board_confirmation' \
             WHEN COALESCE(e.waits, 0) = 1 OR EXISTS (SELECT 1 FROM issues p WHERE p.company_id = i.company_id \
                 AND p.parent_id = i.id AND p.hidden_at IS NULL \
                 AND p.status NOT IN ('done', 'cancelled') \
                 AND COALESCE(p.origin_kind, '') <> 'task_watchdog') THEN 'dependency' \
             WHEN c.status <> 'active' THEN 'company_paused' \
             WHEN a.status IN ('paused', 'terminated', 'pending_approval') THEN 'agent_paused' \
             WHEN i.conversation_agent_id IS NOT NULL OR COALESCE(i.scope, '') = 'chat' \
               OR COALESCE(i.origin_kind, '') = 'chat_channel' THEN 'conversation' \
             WHEN i.status = 'blocked' THEN '{DECLARED}' \
             WHEN r.status = 'cancelled' AND r.agent_id = i.assignee_agent_id \
               AND COALESCE(r.error, '') <> '{USED_BUDGET}' \
               AND COALESCE(r.error_code, '') <> '{USED_BUDGET}' \
               AND NOT {NOBODY_STOPPED} THEN 'user_stop' \
             WHEN r.error_code = 'max_turns_exhausted' AND r.agent_id = i.assignee_agent_id \
               AND json_type(a.runtime_config, '$.heartbeat.maxTurnContinuation.enabled') \
                 = 'false' THEN '{OUT_OF_TURNS}' \
             ELSE '{NONE}' END AS how \
         FROM open_task i JOIN companies c ON c.id = i.company_id \
         JOIN agents a ON a.id = i.assignee_agent_id AND a.company_id = i.company_id \
         LEFT JOIN edge e ON e.company_id = i.company_id AND e.id = i.id \
         LEFT JOIN heartbeat_runs r ON r.id = i.last_run"
    )
}

/// A task as far as the statement alone knows it.
fn found(row: &AnyRow, at: OffsetDateTime) -> StoreResult<StandingTask> {
    let how = text(row, "how")?;
    let touched = text(row, "touched")?;
    let one_of = |all: &[&'static str]| all.iter().copied().find(|word| *word == how);
    let standing = if how == LIVE {
        Standing::Live
    } else if let Some(word) = one_of(&PENDING) {
        Standing::Pending(word)
    } else if let Some(word) = one_of(&WAITING).or_else(|| one_of(&[DECLARED])) {
        Standing::Waiting(word)
    } else if touched > fmt_time(at - GRACE) {
        Standing::Settling
    } else if touched < fmt_time(at - OLD) {
        Standing::Old
    } else if how == OUT_OF_TURNS {
        Standing::Stuck(OUT_OF_TURNS)
    } else {
        // As TS calls them.
        let has_failed = opt_text(row, "last_status")?;
        let has_failed = has_failed.is_some_and(|it| it == "failed" || it == "timed_out");
        Standing::Stuck(if has_failed {
            "retry_offered"
        } else {
            "no_pending_path"
        })
    };
    Ok(StandingTask {
        id: parse_uuid("id", &text(row, "id")?)?,
        company: parse_uuid("company_id", &text(row, "company_id")?)?,
        identifier: opt_text(row, "identifier")?,
        status: text(row, "status")?,
        agent: parse_uuid("assignee_agent_id", &text(row, "assignee_agent_id")?)?,
        project: opt_uuid(row, "project_id")?,
        last_run: opt_uuid(row, "last_run")?,
        touched,
        standing,
    })
}

/// Look at what else keeps a task from going on.
async fn judge_on(
    conn: &mut AnyConnection,
    task: &mut StandingTask,
    at: OffsetDateTime,
) -> StoreResult<()> {
    if !matches!(task.standing, Standing::Stuck(_) | Standing::Old) {
        return Ok(());
    }
    let (company, agent) = (task.company, task.agent);
    let whose = (Some(agent), task.project);
    let why = if active_pause(&mut *conn, company, task.id).await?.is_some()
        || !starts_on(&mut *conn, company, agent).await?
    {
        "agent_paused"
    } else if budgets::block_of_work_on(&mut *conn, company, whose, at)
        .await?
        .is_some()
    {
        "budget"
    } else {
        return Ok(());
    };
    task.standing = Standing::Waiting(why);
    Ok(())
}

async fn one_on(
    conn: &mut AnyConnection,
    task: Uuid,
    at: OffsetDateTime,
) -> StoreResult<Option<StandingTask>> {
    let sql = format!("{} WHERE i.id = ?", columns(at));
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(task.to_string())
        .fetch_optional(&mut *conn)
        .await?;
    let Some(mut task) = row.map(|row| found(&row, at)).transpose()? else {
        return Ok(None);
    };
    judge_on(conn, &mut task, at).await?;
    Ok(Some(task))
}

/// When a person last did more to a task `i` than to look at it.
fn person_did() -> String {
    format!(
        "(SELECT MAX(p.created_at) FROM activity_log p \
         WHERE p.company_id = i.company_id AND p.entity_type = 'issue' AND p.entity_id = i.id \
           AND p.actor_type = 'user' AND p.action IN {PERSONS_ACTS})"
    )
}

/// When a task went on by itself since a person did something, the last first.
async fn times_on(conn: &mut AnyConnection, task: &StandingTask) -> StoreResult<Vec<String>> {
    // Agents can file what they like, but not as the server.
    let sql = format!(
        "SELECT a.created_at FROM activity_log a JOIN issues i ON i.id = a.entity_id \
         WHERE a.company_id = ? AND a.entity_type = 'issue' AND a.entity_id = ? \
           AND a.actor_type = 'system' AND a.action = '{CONTINUED}' \
           AND a.created_at > COALESCE({}, '') \
         ORDER BY a.created_at DESC LIMIT {MOST_TIMES}",
        person_did()
    );
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(task.company.to_string())
        .bind(task.id.to_string())
        .fetch_all(conn)
        .await?)
}

/// A task that is to go on now, why, and how often it did so far.
type Stands = (StandingTask, &'static str, usize);

async fn stands_on(
    conn: &mut AnyConnection,
    (company, task): (Uuid, Uuid),
    at: OffsetDateTime,
) -> StoreResult<Result<Stands, Continued>> {
    let task = one_on(&mut *conn, task, at).await?;
    let Some(task) = task.filter(|task| task.company == company) else {
        return Ok(Err(Continued::No));
    };
    let Standing::Stuck(reason) = task.standing else {
        return Ok(Err(Continued::No));
    };
    let times = times_on(conn, &task).await?;
    let is_early = times.first().is_some_and(|last| {
        let wait = Duration::minutes(WAITS[times.len() - 1]);
        *last > fmt_time(at - wait)
    });
    Ok(match is_early {
        true => Err(Continued::Later),
        false => Ok((task, reason, times.len())),
    })
}

impl Store {
    /// The open tasks of agents in a company that `scope` may read, those that
    /// something happened to last first, and how many there are.
    pub async fn standing_tasks(
        &self,
        company: Uuid,
        scope: &ReadScope,
        at: OffsetDateTime,
    ) -> StoreResult<(Vec<StandingTask>, i64)> {
        let mut conn = self.pool().acquire().await?;
        let readable = issue_read_condition("i", scope);
        let rows = format!(
            "{} WHERE i.company_id = ? AND {} ORDER BY i.updated_at DESC, i.id LIMIT {MOST_TASKS}",
            columns(at),
            readable.sql
        );
        let count = format!(
            "SELECT COUNT(*) FROM issues i JOIN agents a ON a.id = i.assignee_agent_id \
               AND a.company_id = i.company_id \
             WHERE i.company_id = ? AND i.status IN ('todo', 'in_progress', 'blocked') \
               AND i.assignee_user_id IS NULL AND i.hidden_at IS NULL \
               AND i.harness_kind IS NULL AND {}",
            readable.sql
        );
        let mut rows = sqlx::query(sqlx::AssertSqlSafe(rows)).bind(company.to_string());
        let mut count = sqlx::query_scalar(sqlx::AssertSqlSafe(count)).bind(company.to_string());
        for bind in readable.binds {
            rows = rows.bind(bind.clone());
            count = count.bind(bind);
        }
        let rows = rows.fetch_all(&mut *conn).await?;
        let count = count.fetch_one(&mut *conn).await?;
        let mut tasks = Vec::with_capacity(rows.len());
        for row in &rows {
            let mut task = found(row, at)?;
            judge_on(&mut conn, &mut task, at).await?;
            tasks.push(task);
        }
        Ok((tasks, count))
    }

    /// The tasks of all companies that may stand still, the newest first.
    pub async fn tasks_that_may_stand(&self, at: OffsetDateTime) -> StoreResult<Vec<StandingTask>> {
        let sql = format!(
            "SELECT * FROM ({}) t WHERE t.how IN ('{NONE}', '{OUT_OF_TURNS}') \
               AND t.touched <= ? AND t.touched >= ? \
             ORDER BY t.touched DESC, t.id LIMIT {MOST_TASKS}",
            columns(at)
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(fmt_time(at - GRACE))
            .bind(fmt_time(at - OLD))
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(|row| found(row, at)).collect()
    }

    /// Have the agent of a task that stands still go on with it, or ask a
    /// person when that did not help. All of it happens or nothing.
    pub async fn continue_standing(
        &self,
        (company, task): (Uuid, Uuid),
        at: OffsetDateTime,
    ) -> StoreResult<Continued> {
        // Most of the time nothing is to be done, for which others need not wait.
        {
            let mut conn = self.pool().acquire().await?;
            if let Err(no) = stands_on(&mut conn, (company, task), at).await? {
                return Ok(no);
            }
        }
        let mut tx = self.begin_tree_write(company).await?;
        let (task, reason, times) = match stands_on(&mut tx, (company, task), at).await? {
            Ok(stands) => stands,
            Err(no) => return Ok(no),
        };
        if times >= MOST_TIMES || reason == OUT_OF_TURNS {
            self.ask_about_on(&mut tx, &task, reason, times).await?;
            tx.commit().await?;
            return Ok(Continued::Asked);
        }
        let details = json!({
            "identifier": task.identifier,
            "message": "Continued automatically. Nothing was running or scheduled, so Paperclip \
                        queued the task again.",
            "outcome": "queued",
            "violation": reason,
            "attempt": times + 1,
            "maxAttempts": MOST_TIMES,
        });
        self.file_standing_on(&mut tx, &task, CONTINUED, &details)
            .await?;
        let (source, why) = match task.last_run {
            Some(_) => ("automation", "issue_continuation_needed"),
            None => ("assignment", "issue_assigned"),
        };
        let mut payload = json!({
            "wakeReason": why,
            "source": "issue.assigned_work_invariant",
            "issueId": task.id,
            "assignedWorkViolation": reason,
        });
        if let Some(run) = task.last_run {
            payload["previousRunId"] = json!(run);
        }
        let wake = WakeupInput {
            company_id: company,
            agent_id: task.agent,
            issue_id: Some(task.id),
            source,
            trigger_detail: Some("system"),
            payload: &payload,
            idempotency_key: None,
            actor_type: Some("system"),
            actor_id: Some("assigned_work"),
        };
        self.enqueue_wakeup_inner(&mut tx, &wake, WakeAdmission::Normal)
            .await?;
        tx.commit().await?;
        Ok(Continued::Yes)
    }

    async fn ask_about_on(
        &self,
        conn: &mut AnyConnection,
        task: &StandingTask,
        reason: &str,
        times: usize,
    ) -> StoreResult<()> {
        let stamp = fmt_time(now());
        let run = task.last_run.map(|run| run.to_string());
        let next = match reason {
            OUT_OF_TURNS => {
                "The last run took as many turns as it may, and the agent is set up not to go on \
                 by itself after that. Have it go on, or close the task."
            }
            _ => {
                "The agent went on with this task several times and neither finished it nor said \
                 what it waits for. Say on the task what should happen, or close it."
            }
        };
        let new = UpsertIssueRecoveryAction {
            company_id: task.company,
            source_issue_id: task.id,
            recovery_issue_id: None,
            kind: CAUSE.to_owned(),
            owner_type: Some("board".to_owned()),
            owner_agent_id: None,
            owner_user_id: None,
            previous_owner_agent_id: Some(task.agent),
            return_owner_agent_id: Some(task.agent),
            cause: CAUSE.to_owned(),
            // Another one each time, as somebody may have put the last aside.
            fingerprint: format!("assigned_work:{}:{stamp}", task.id),
            evidence: Some(json!({
                "sourceIssueId": task.id,
                "sourceIdentifier": task.identifier,
                "latestRunId": run,
                "runId": run,
                "sourceIssueStatus": task.status,
                "continuations": times,
            })),
            evidence_on_create: None,
            next_action: next.to_owned(),
            wake_policy: None,
            monitor_policy: None,
            max_attempts: None,
            timeout_at: None,
            last_attempt_at: None,
            attempt_count: Some(times as i64),
            supersede_on_identity_change: false,
            create_only: true,
            preserve_existing_owner: false,
        };
        let made = Self::insert_recovery_action_on(&mut *conn, &new, "board", &stamp).await?;
        let details = json!({
            "identifier": task.identifier,
            "recoveryActionId": made.id,
            "cause": CAUSE,
            "message": next,
        });
        self.file_standing_on(conn, task, ASKED, &details).await
    }

    async fn file_standing_on(
        &self,
        conn: &mut AnyConnection,
        task: &StandingTask,
        action: &str,
        details: &serde_json::Value,
    ) -> StoreResult<()> {
        let id = task.id.to_string();
        let (who, agent) = ("system", Some(task.agent));
        self.log_activity_on(
            conn,
            task.company,
            who,
            who,
            action,
            "issue",
            &id,
            agent,
            None,
            details,
        )
        .await
    }

    /// End what people were asked, where one did something about the task since
    /// or the task went another way or has a newer run. How many those were.
    pub async fn settle_standing(&self) -> StoreResult<usize> {
        let sql = format!(
            "SELECT m.id, m.company_id, m.source_issue_id FROM issue_recovery_actions m \
             JOIN issues i ON i.id = m.source_issue_id AND i.company_id = m.company_id \
             WHERE m.status IN ('active', 'escalated') AND m.cause = '{CAUSE}' \
               AND m.fingerprint LIKE 'assigned_work:%' \
               AND (i.status NOT IN ('todo', 'in_progress') OR i.hidden_at IS NOT NULL \
                 OR i.assignee_user_id IS NOT NULL \
                 OR COALESCE(i.assignee_agent_id, '') <> COALESCE(m.return_owner_agent_id, '') \
                 OR COALESCE({}, '') > m.created_at \
                 OR EXISTS (SELECT 1 FROM heartbeat_runs r WHERE r.company_id = i.company_id \
                   AND r.issue_id = i.id AND r.created_at > m.created_at \
                   AND NOT {TOOK_ITS_PLACE}))",
            person_did()
        );
        let over = sqlx::query(sqlx::AssertSqlSafe(sql))
            .fetch_all(self.pool())
            .await?;
        let mut count = 0;
        for row in &over {
            let company = parse_uuid("company_id", &text(row, "company_id")?)?;
            let (id, task) = (text(row, "id")?, text(row, "source_issue_id")?);
            let stamp = fmt_time(now());
            let mut tx = self.begin_tree_write(company).await?;
            let ended = sqlx::query(
                "UPDATE issue_recovery_actions SET status = 'resolved', outcome = 'restored', \
                 resolution_note = 'source_state_changed', resolved_at = ?, updated_at = ? \
                 WHERE id = ? AND status IN ('active', 'escalated')",
            )
            .bind(&stamp)
            .bind(&stamp)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
            if ended.rows_affected() == 0 {
                continue;
            }
            let details = json!({
                "recoveryActionId": id,
                "outcome": "restored",
                "source": "issue.assigned_work_invariant",
            });
            let who = "system";
            self.log_activity_on(
                &mut tx, company, who, who, SETTLED, "issue", &task, None, None, &details,
            )
            .await?;
            tx.commit().await?;
            count += 1;
        }
        Ok(count)
    }
}

/// Whether the agent could not be woken for now, which is no error.
pub fn is_refused(err: &StoreError) -> bool {
    matches!(
        err,
        StoreError::Conflict(_) | StoreError::NotStartedByOthers | StoreError::IssuePaused(_)
    )
}
