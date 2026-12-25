//! What is known of the runs that work now, for the dashboard and for the
//! task that they work on (P06; TS `services/company-live-runs.ts`,
//! `issue-run-presence.ts` and the reads of `execution-projection.ts`).

use std::collections::{HashMap, HashSet};

use paperclip_domain::appearance::Appearance;
use paperclip_domain::{HeartbeatRun, new_id, now};
use serde_json::{Value, json};
use sqlx::Row;
use sqlx::any::AnyRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::automation::ask;
use super::workspace_choice::held_by_others;
use super::{Store, StoreResult, fmt_time, opt_text, parse_uuid, text};

/// So many ids go into one statement.
const CHUNK: usize = 200;
/// So many runs of each kind are looked at for the cards of a dashboard.
const MOST_CANDIDATES: i64 = 1000;
/// Events of a run after this many are not kept.
pub(super) const MOST_EVENTS: i64 = 10_000;

/// Why a run that waits cannot start yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitsFor {
    /// The run before it on the task has not let go of it.
    Predecessor,
    /// Another run works in its folder.
    Workspace,
    /// The server holds back all new work. Only the server knows of it.
    Maintenance,
}

/// The last that a run said.
#[derive(Debug, Clone)]
pub struct LastOutput {
    pub at: String,
    pub seq: i64,
    pub stream: Option<String>,
}

/// What a person can decide about a run that says nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SilenceDecision {
    /// Not to hear of it until some time.
    Snooze,
    /// To let it go on, and hear of it later.
    Continue,
    /// That it is fine for this run.
    Dismiss,
}

impl SilenceDecision {
    pub fn parse(text: &str) -> Option<Self> {
        let all = [Self::Snooze, Self::Continue, Self::Dismiss];
        all.into_iter().find(|one| one.as_str() == text)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Snooze => "snooze",
            Self::Continue => "continue",
            Self::Dismiss => "dismissed_false_positive",
        }
    }
}

/// What somebody has to do before the task can go on after this run.
#[derive(Debug, Clone)]
pub struct Recovery {
    pub cause: String,
    pub next_action: String,
}

#[derive(Debug, Clone)]
pub struct ShownRun {
    pub id: String,
    pub company: String,
    pub agent: String,
    pub agent_name: String,
    pub appearance: Appearance,
    pub adapter: String,
    pub status: String,
    pub scope: String,
    pub task: Option<String>,
    pub source: String,
    pub trigger: Option<String>,
    pub wakeup: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub error_code: Option<String>,
    pub retry_of: Option<String>,
    pub retry_at: Option<String>,
    pub retries: i64,
    pub context: Option<Value>,
    pub usage: Option<Value>,
    pub result: Option<Value>,
    /// A server says that it works on it.
    pub is_confirmed: bool,
    pub waits_for: Option<WaitsFor>,
    pub last_output: Option<LastOutput>,
    /// How long its log is.
    pub log_bytes: Option<i64>,
    /// Until when nobody wants to hear that it is silent, and whether that is
    /// known to be fine.
    pub quiet_until: Option<String>,
    pub is_dismissed: bool,
    pub recovery: Option<Recovery>,
    /// The kinds of the questions that are open on its task, once it is done.
    pub questions: Vec<String>,
}

/// Stored JSON that cannot be read counts as none.
fn parsed(row: &AnyRow, name: &str) -> StoreResult<Option<Value>> {
    let stored = opt_text(row, name)?;
    Ok(stored.and_then(|text| serde_json::from_str(&text).ok()))
}

fn shown_from(row: &AnyRow) -> StoreResult<ShownRun> {
    let is = |name: &str| -> StoreResult<bool> { Ok(row.try_get::<i64, _>(name)? > 0) };
    let updated_at = text(row, "updated_at")?;
    let next_seq: i64 = row.try_get("next_event_seq")?;
    let last_output = match opt_text(row, "output_at")? {
        // What came after the last event that was kept is not there, but the
        // run was touched for it.
        Some(_) if next_seq > MOST_EVENTS + 1 => Some(LastOutput {
            at: updated_at.clone(),
            seq: next_seq - 1,
            stream: opt_text(row, "output_stream")?,
        }),
        Some(at) => Some(LastOutput {
            at,
            seq: row.try_get("output_seq")?,
            stream: opt_text(row, "output_stream")?,
        }),
        None => None,
    };
    let waits_for = if is("is_fenced")? {
        Some(WaitsFor::Predecessor)
    } else if is("is_held")? {
        Some(WaitsFor::Workspace)
    } else {
        None
    };
    Ok(ShownRun {
        id: text(row, "id")?,
        company: text(row, "company_id")?,
        agent: text(row, "agent_id")?,
        agent_name: text(row, "agent_name")?,
        appearance: Appearance::of(
            opt_text(row, "appearance")?.as_deref(),
            parse_uuid("agent_id", &text(row, "agent_id")?)?,
        ),
        adapter: text(row, "adapter_type")?,
        status: text(row, "status")?,
        scope: text(row, "scope_kind")?,
        task: opt_text(row, "issue_id")?,
        source: text(row, "invocation_source")?,
        trigger: opt_text(row, "trigger_detail")?,
        wakeup: opt_text(row, "wakeup_request_id")?,
        started_at: opt_text(row, "started_at")?,
        finished_at: opt_text(row, "finished_at")?,
        created_at: text(row, "created_at")?,
        updated_at,
        error_code: opt_text(row, "error_code")?,
        retry_of: opt_text(row, "retry_of_run_id")?,
        retry_at: opt_text(row, "scheduled_retry_at")?,
        retries: row.try_get("retries")?,
        context: parsed(row, "context_snapshot")?,
        usage: parsed(row, "usage_json")?,
        result: parsed(row, "result_json")?,
        is_confirmed: is("is_confirmed")?,
        waits_for,
        last_output,
        log_bytes: row.try_get("log_bytes")?,
        quiet_until: None,
        is_dismissed: false,
        recovery: None,
        questions: Vec::new(),
    })
}

/// A run `r` that waits until another on its task, which may still work, or a
/// stop of the task has let go.
const FENCED: &str = "EXISTS (SELECT 1 FROM issues i \
     WHERE i.id = r.issue_id AND i.company_id = r.company_id AND ( \
       i.tree_released_execution_run_id IS NOT NULL OR EXISTS ( \
         SELECT 1 FROM heartbeat_runs b WHERE b.company_id = i.company_id AND b.id <> r.id \
           AND (b.id = i.checkout_run_id OR b.id = i.execution_run_id) \
           AND b.tree_executor_boot_id IS NOT NULL)))";

impl Store {
    async fn run_ids(
        &self,
        sql: String,
        values: Vec<String>,
        most: i64,
    ) -> StoreResult<Vec<String>> {
        let mut query = sqlx::query_scalar(sqlx::AssertSqlSafe(sql));
        for value in values {
            query = query.bind(value);
        }
        Ok(query.bind(most).fetch_all(self.pool()).await?)
    }

    /// The runs that wait or work, those at work first.
    pub async fn live_run_ids(&self, company: Uuid, most: i64) -> StoreResult<Vec<String>> {
        let sql = "SELECT id FROM heartbeat_runs \
             WHERE company_id = ? AND status IN ('queued', 'running') \
             ORDER BY CASE status WHEN 'running' THEN 0 ELSE 1 END, created_at DESC, id DESC \
             LIMIT ?";
        self.run_ids(sql.to_owned(), vec![company.to_string()], most)
            .await
    }

    /// The last runs that neither wait nor work.
    pub async fn past_run_ids(&self, company: Uuid, most: i64) -> StoreResult<Vec<String>> {
        let sql = "SELECT id FROM heartbeat_runs \
             WHERE company_id = ? AND status NOT IN ('queued', 'running') \
             ORDER BY created_at DESC, id DESC LIMIT ?";
        self.run_ids(sql.to_owned(), vec![company.to_string()], most)
            .await
    }

    /// The last run of each task, and each run without one: first those of
    /// which a run waits or works.
    pub async fn card_run_ids(&self, company: Uuid, most: usize) -> StoreResult<Vec<String>> {
        let mut seen = HashSet::new();
        let mut found = Vec::new();
        for live in ["AND status IN ('queued', 'running')", ""] {
            let sql = format!(
                "SELECT id, issue_id FROM heartbeat_runs WHERE company_id = ? {live} \
                 ORDER BY created_at DESC, id DESC LIMIT ?"
            );
            let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(company.to_string())
                .bind(MOST_CANDIDATES)
                .fetch_all(self.pool())
                .await?;
            for row in &rows {
                if found.len() == most {
                    return Ok(found);
                }
                let id = text(row, "id")?;
                let card = opt_text(row, "issue_id")?.unwrap_or_else(|| id.clone());
                if seen.insert(card) {
                    found.push(id);
                }
            }
        }
        Ok(found)
    }

    /// The runs that wait or work on this task, the newest first.
    pub async fn live_run_ids_of(&self, company: Uuid, task: Uuid) -> StoreResult<Vec<String>> {
        let sql = "SELECT id FROM heartbeat_runs \
             WHERE company_id = ? AND issue_id = ? AND status IN ('queued', 'running') \
             ORDER BY created_at DESC, id DESC LIMIT ?";
        let values = vec![company.to_string(), task.to_string()];
        self.run_ids(sql.to_owned(), values, i64::from(i32::MAX))
            .await
    }

    /// The run that says how it goes with this task: the one that holds it,
    /// else one at work, else the last.
    pub async fn telling_run_id(
        &self,
        company: Uuid,
        task: Uuid,
        holder: Option<Uuid>,
    ) -> StoreResult<Option<String>> {
        let sql = "SELECT id FROM heartbeat_runs WHERE company_id = ? AND issue_id = ? \
             ORDER BY CASE WHEN id = ? THEN 0 WHEN status = 'running' THEN 1 ELSE 2 END, \
               created_at DESC, id DESC LIMIT ?";
        let holder = holder.map(|id| id.to_string()).unwrap_or_default();
        let values = vec![company.to_string(), task.to_string(), holder];
        Ok(self.run_ids(sql.to_owned(), values, 1).await?.pop())
    }

    /// These runs of the company, in this order.
    pub async fn shown_runs(&self, company: Uuid, ids: &[String]) -> StoreResult<Vec<ShownRun>> {
        let company = company.to_string();
        let mut found = HashMap::new();
        for ids in ids.chunks(CHUNK) {
            let sql = format!(
                "SELECT r.id, r.company_id, r.agent_id, a.name AS agent_name, a.appearance, a.adapter_type, \
                   r.status, r.scope_kind, r.issue_id, r.invocation_source, r.trigger_detail, \
                   r.wakeup_request_id, r.started_at, r.finished_at, r.created_at, r.updated_at, \
                   r.error_code, r.retry_of_run_id, r.scheduled_retry_at, \
                   CAST(r.scheduled_retry_attempt AS BIGINT) AS retries, r.context_snapshot, \
                   r.usage_json, r.result_json, r.next_event_seq, r.log_bytes, \
                   CAST(CASE WHEN r.tree_executor_lease_until > {clock} THEN 1 ELSE 0 END \
                     AS BIGINT) AS is_confirmed, \
                   CAST(CASE WHEN r.status = 'queued' AND {FENCED} THEN 1 ELSE 0 END \
                     AS BIGINT) AS is_fenced, \
                   CAST(CASE WHEN r.status = 'queued' AND r.issue_id IS NOT NULL AND ({held}) > 0 \
                     THEN 1 ELSE 0 END AS BIGINT) AS is_held, \
                   e.created_at AS output_at, e.seq AS output_seq, e.stream AS output_stream \
                 FROM heartbeat_runs r \
                 JOIN agents a ON a.id = r.agent_id AND a.company_id = r.company_id \
                 LEFT JOIN heartbeat_run_events e ON e.run_id = r.id AND e.seq = ( \
                   SELECT MAX(l.seq) FROM heartbeat_run_events l \
                   WHERE l.run_id = r.id AND l.event_type = 'log') \
                 WHERE r.company_id = ? AND r.id IN ({marks})",
                clock = self.lease_clock(),
                held = held_by_others("r.id", "r.issue_id"),
                marks = vec!["?"; ids.len()].join(", "),
            );
            let values = std::iter::once(company.clone()).chain(ids.iter().cloned());
            for row in ask!(sql, values).fetch_all(self.pool()).await? {
                let run = shown_from(&row)?;
                found.insert(run.id.clone(), run);
            }
        }
        let mut runs: Vec<ShownRun> = ids.iter().filter_map(|id| found.remove(id)).collect();
        self.add_recoveries(&company, &mut runs).await?;
        self.add_questions(&company, &mut runs).await?;
        self.add_decisions(&mut runs).await?;
        Ok(runs)
    }

    /// Those that are open and that were begun for one of these runs.
    async fn add_recoveries(&self, company: &str, runs: &mut [ShownRun]) -> StoreResult<()> {
        let tasks: HashSet<String> = runs.iter().filter_map(|run| run.task.clone()).collect();
        let tasks: Vec<String> = tasks.into_iter().collect();
        let mut by_run = HashMap::new();
        for tasks in tasks.chunks(CHUNK) {
            let sql = format!(
                "SELECT source_issue_id, cause, next_action, evidence FROM issue_recovery_actions \
                 WHERE company_id = ? AND source_issue_id IN ({}) \
                   AND status IN ('active', 'escalated') ORDER BY updated_at, id",
                vec!["?"; tasks.len()].join(", ")
            );
            let values = std::iter::once(company.to_owned()).chain(tasks.iter().cloned());
            for row in ask!(sql, values).fetch_all(self.pool()).await? {
                let evidence = parsed(&row, "evidence")?.unwrap_or_default();
                for key in ["runId", "sourceRunId"] {
                    if let Some(run) = evidence[key].as_str() {
                        let recovery = Recovery {
                            cause: text(&row, "cause")?,
                            next_action: text(&row, "next_action")?,
                        };
                        by_run.insert((text(&row, "source_issue_id")?, run.to_owned()), recovery);
                    }
                }
            }
        }
        for run in runs {
            // One of another task is nothing for the readers of this one.
            let task = run.task.clone().unwrap_or_default();
            run.recovery = by_run.remove(&(task, run.id.clone()));
        }
        Ok(())
    }

    /// What was decided about those at work, should they be silent.
    async fn add_decisions(&self, runs: &mut [ShownRun]) -> StoreResult<()> {
        let live = runs.iter().filter(|run| run.status == "running");
        let ids: Vec<String> = live.map(|run| run.id.clone()).collect();
        let mut by_run = HashMap::new();
        for ids in ids.chunks(CHUNK) {
            let sql = format!(
                "SELECT run_id, MAX(snoozed_until) AS until, \
                   CAST(SUM(CASE WHEN decision = 'dismissed_false_positive' THEN 1 ELSE 0 END) \
                     AS BIGINT) AS dismissed \
                 FROM heartbeat_run_watchdog_decisions WHERE run_id IN ({}) GROUP BY run_id",
                vec!["?"; ids.len()].join(", ")
            );
            for row in ask!(sql, ids.iter().cloned())
                .fetch_all(self.pool())
                .await?
            {
                let decided = (
                    opt_text(&row, "until")?,
                    row.try_get::<i64, _>("dismissed")? > 0,
                );
                by_run.insert(text(&row, "run_id")?, decided);
            }
        }
        for run in runs {
            if let Some((until, is_dismissed)) = by_run.remove(&run.id) {
                run.quiet_until = until;
                run.is_dismissed = is_dismissed;
            }
        }
        Ok(())
    }

    /// Note what a person decided about a run that is silent.
    pub async fn decide_silence(
        &self,
        run: &HeartbeatRun,
        by: &str,
        decision: SilenceDecision,
        until: Option<OffsetDateTime>,
        reason: Option<&str>,
    ) -> StoreResult<Value> {
        let (id, stamp) = (new_id().to_string(), fmt_time(now()));
        let until = until.map(fmt_time);
        let mut tx = self.begin_write().await?;
        sqlx::query(
            "INSERT INTO heartbeat_run_watchdog_decisions (id, company_id, run_id, decision, \
               snoozed_until, reason, created_by_user_id, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.clone())
        .bind(run.company_id.to_string())
        .bind(run.id.to_string())
        .bind(decision.as_str())
        .bind(until.clone())
        .bind(reason.map(str::to_owned))
        .bind(by.to_owned())
        .bind(stamp.clone())
        .execute(&mut *tx)
        .await?;
        let action = match decision {
            SilenceDecision::Snooze => "heartbeat.watchdog_snoozed",
            _ => "heartbeat.watchdog_decision_recorded",
        };
        let about = run.id.to_string();
        let details = json!({
            "decision": decision.as_str(), "snoozedUntil": until, "reason": reason,
        });
        self.log_activity_on(
            &mut tx,
            run.company_id,
            "user",
            by,
            action,
            "heartbeat_run",
            &about,
            None,
            Some(run.id),
            &details,
        )
        .await?;
        tx.commit().await?;
        Ok(json!({
            "id": id,
            "companyId": run.company_id,
            "runId": run.id,
            "evaluationIssueId": null,
            "decision": decision.as_str(),
            "snoozedUntil": until,
            "reason": reason,
            "createdByAgentId": null,
            "createdByUserId": by,
            "createdByRunId": null,
            "createdAt": stamp,
        }))
    }

    async fn add_questions(&self, company: &str, runs: &mut [ShownRun]) -> StoreResult<()> {
        let done = runs.iter().filter(|run| run.status == "succeeded");
        let tasks: HashSet<String> = done.filter_map(|run| run.task.clone()).collect();
        let tasks: Vec<String> = tasks.into_iter().collect();
        let mut by_task: HashMap<String, Vec<String>> = HashMap::new();
        for tasks in tasks.chunks(CHUNK) {
            let sql = format!(
                "SELECT issue_id, kind FROM issue_thread_interactions \
                 WHERE company_id = ? AND issue_id IN ({}) AND status = 'pending'",
                vec!["?"; tasks.len()].join(", ")
            );
            let values = std::iter::once(company.to_owned()).chain(tasks.iter().cloned());
            for row in ask!(sql, values).fetch_all(self.pool()).await? {
                let kinds = by_task.entry(text(&row, "issue_id")?).or_default();
                kinds.push(text(&row, "kind")?);
            }
        }
        for run in runs.iter_mut().filter(|run| run.status == "succeeded") {
            let kinds = run.task.as_ref().and_then(|task| by_task.get(task));
            run.questions = kinds.cloned().unwrap_or_default();
        }
        Ok(())
    }
}
