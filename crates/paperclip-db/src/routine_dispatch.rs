//! Firing a routine (P10 S5a, plan
//! `docs/plans/parity/p10-routine-history.md`): its run, the task and the
//! agent's wake-up in one transaction. Mirrors TS `dispatchRoutineRun` and
//! `routine-run-status.ts`.

use std::str::FromStr;

use paperclip_domain::IssuePriority;
use serde_json::{Value, json};
use sqlx::{AnyConnection, Row};
use uuid::Uuid;

use super::resource_visibility::ReadScope;
use super::routine_revisions::{check_places_on, latest_on};
use super::routine_variables::{self, Values};
use super::{
    IssueCreator, NewIssue, Store, StoreError, StoreResult, WakeAdmission, WakeupInput, fmt_time,
    identity_stampable, new_id, now, p10_canonical, p10_sha256_hex, parse_uuid,
};

/// What makes a routine fire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineSource {
    Schedule,
    Manual,
    Api,
    Webhook,
}

impl RoutineSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Schedule => "schedule",
            Self::Manual => "manual",
            Self::Api => "api",
            Self::Webhook => "webhook",
        }
    }

    /// Nobody is there: it needs a trigger that is on.
    fn automatic(self) -> bool {
        matches!(self, Self::Schedule | Self::Webhook)
    }
}

pub struct RoutineDispatch<'a> {
    pub company_id: Uuid,
    pub routine_id: Uuid,
    pub trigger_id: Option<Uuid>,
    pub source: RoutineSource,
    pub payload: Option<&'a Value>,
    /// Values for this run's variables.
    pub variables: Option<&'a Values>,
    /// Another agent or project for this run only. The caller has checked
    /// that the agent can take it.
    pub assignee_agent_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    /// Who must be able to open that project.
    pub scope: &'a ReadScope,
    /// One run for each key of a trigger, or of runs without one.
    pub idempotency_key: Option<&'a str>,
    /// The same key again is an attack, not a retry.
    pub reject_replay: bool,
    /// Whoever starts it by hand. A person's run works for them, and its
    /// task is theirs. What an agent starts is as private as the task it
    /// is on.
    pub by: &'a IssueCreator,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchedRoutine {
    pub run_id: Uuid,
    /// Its task, or the open one it joined or was skipped for.
    pub issue_id: Uuid,
    pub status: String,
    /// It had run for this key before.
    pub repeated: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    #[error("{0}")]
    NotActive(&'static str),
    #[error("Webhook replay detected")]
    Replay,
    #[error("previous delivery failed")]
    PreviousFailed,
    #[error("routine has no assignee agent")]
    NoAssignee,
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl From<sqlx::Error> for DispatchError {
    fn from(err: sqlx::Error) -> Self {
        Self::Store(err.into())
    }
}

/// The routine as it is when it fires.
struct Firing {
    routine: Value,
    title: String,
    description: Option<String>,
    payload: Option<Value>,
    assignee: Option<Uuid>,
    project: Option<Uuid>,
    revision: Option<Uuid>,
    responsible: Option<String>,
    fingerprint: String,
}

fn optional_uuid(row: &Value, field: &str) -> StoreResult<Option<Uuid>> {
    row[field]
        .as_str()
        .map(|id| parse_uuid(field, id))
        .transpose()
}

async fn routine_on(conn: &mut AnyConnection, request: &RoutineDispatch<'_>) -> StoreResult<Value> {
    let row = sqlx::query(
        "SELECT title, description, status, priority, project_id, goal_id, parent_issue_id, \
         assignee_agent_id, concurrency_policy, variables, responsible_user_id \
         FROM routines WHERE id = ? AND company_id = ?",
    )
    .bind(request.routine_id.to_string())
    .bind(request.company_id.to_string())
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| StoreError::NotFound(format!("routine {}", request.routine_id)))?;
    let text = |column: &str| row.try_get::<Option<String>, _>(column);
    let variables: Value = serde_json::from_str(&text("variables")?.unwrap_or_default())
        .map_err(|err| StoreError::InvalidJson("variables".to_owned(), err.to_string()))?;
    Ok(json!({
        "title": text("title")?,
        "description": text("description")?,
        "status": text("status")?,
        "priority": text("priority")?,
        "projectId": text("project_id")?,
        "goalId": text("goal_id")?,
        "parentIssueId": text("parent_issue_id")?,
        "assigneeAgentId": text("assignee_agent_id")?,
        "concurrencyPolicy": text("concurrency_policy")?,
        "variables": variables,
        "responsibleUserId": text("responsible_user_id")?,
    }))
}

/// Refuse a firing that was turned off since it was decided on.
async fn check_on(
    conn: &mut AnyConnection,
    request: &RoutineDispatch<'_>,
    routine: &Value,
) -> Result<(), DispatchError> {
    if routine["status"] == "archived" {
        return Err(DispatchError::NotActive("Routine is archived"));
    }
    let automatic = request.source.automatic();
    let Some(trigger) = request.trigger_id else {
        return match automatic {
            true => Err(DispatchError::NotActive("routine trigger is not active")),
            false => Ok(()),
        };
    };
    let on: Option<i64> = sqlx::query_scalar(
        "SELECT enabled FROM routine_triggers WHERE id = ? AND routine_id = ? AND archived = 0",
    )
    .bind(trigger.to_string())
    .bind(request.routine_id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    match on {
        None => Err(StoreError::NotFound("Routine trigger not found".to_owned()).into()),
        Some(1) if !automatic || routine["status"] == "active" => Ok(()),
        Some(_) => Err(DispatchError::NotActive("routine trigger is not active")),
    }
}

/// The run already made for this key.
async fn earlier_on(
    conn: &mut AnyConnection,
    request: &RoutineDispatch<'_>,
) -> Result<Option<DispatchedRoutine>, DispatchError> {
    let Some(key) = request.idempotency_key else {
        return Ok(None);
    };
    let row = sqlx::query(
        "SELECT id, linked_issue_id, status FROM routine_runs \
         WHERE company_id = ? AND routine_id = ? AND source = ? AND idempotency_key = ? \
           AND COALESCE(trigger_id, '') = ? ORDER BY created_at, id LIMIT 1",
    )
    .bind(request.company_id.to_string())
    .bind(request.routine_id.to_string())
    .bind(request.source.as_str())
    .bind(key.to_owned())
    .bind(
        request
            .trigger_id
            .map_or_else(String::new, |id| id.to_string()),
    )
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if request.reject_replay {
        return Err(DispatchError::Replay);
    }
    let Some(issue) = row.try_get::<Option<String>, _>("linked_issue_id")? else {
        return Err(DispatchError::PreviousFailed);
    };
    Ok(Some(DispatchedRoutine {
        run_id: parse_uuid("id", &row.try_get::<String, _>("id")?)?,
        issue_id: parse_uuid("linked_issue_id", &issue)?,
        status: row.try_get("status")?,
        repeated: true,
    }))
}

/// Fill in what this firing says and where it goes.
async fn prepare_on(
    conn: &mut AnyConnection,
    request: &RoutineDispatch<'_>,
    routine: Value,
) -> Result<Firing, DispatchError> {
    if let Some(project) = request.project_id {
        let place = json!({ "projectId": project });
        check_places_on(conn, request.company_id, request.scope, &place).await?;
    }
    let empty = Vec::new();
    let variables = routine["variables"].as_array().unwrap_or(&empty);
    let webhook = request.source == RoutineSource::Webhook;
    let given = routine_variables::provided(webhook, request.payload, request.variables);
    let values = routine_variables::resolve(variables, &given).map_err(DispatchError::Invalid)?;
    let stamp = now();
    let fill = |field: &str| {
        let template = routine[field].as_str()?;
        Some(routine_variables::fill(template, &values, stamp))
    };
    let title = fill("title").unwrap_or_default();
    let description = fill("description").filter(|text| !text.trim().is_empty());
    // The values used are kept with what was sent.
    let mut payload = request.payload.cloned();
    if !values.is_empty() {
        let mut whole = payload.unwrap_or_else(|| json!({}));
        let mut all = whole["variables"].as_object().cloned().unwrap_or_default();
        all.extend(values.clone());
        whole["variables"] = Value::Object(all);
        payload = Some(whole);
    }

    let latest = latest_on(conn, request.routine_id)
        .await?
        .unwrap_or_default();
    let revision = optional_uuid(&latest, "id")?;
    let person = request.by.user_id.clone();
    let responsible = person.filter(|id| identity_stampable(id)).or_else(|| {
        let theirs = latest["responsibleUserId"].as_str();
        let theirs = theirs.or_else(|| routine["responsibleUserId"].as_str());
        theirs.map(str::to_owned)
    });
    let assignee = match request.assignee_agent_id {
        Some(agent) => Some(agent),
        None => optional_uuid(&routine, "assigneeAgentId")?,
    };
    let project = match request.project_id {
        Some(project) => Some(project),
        None => optional_uuid(&routine, "projectId")?,
    };
    // Two firings are the same work when all of this is the same.
    let fingerprint = p10_sha256_hex(&p10_canonical(&json!({
        "payload": payload,
        "projectId": project,
        "assigneeAgentId": assignee,
        "routineRevisionId": revision,
        "title": title,
        "description": description,
        "createdByRunId": request.by.run_id,
    })));
    Ok(Firing {
        routine,
        title,
        description,
        payload,
        assignee,
        project,
        revision,
        responsible,
        fingerprint,
    })
}

/// The open task of the same work that an agent is on or is about to be.
async fn live_issue_on(
    conn: &mut AnyConnection,
    request: &RoutineDispatch<'_>,
    fingerprint: &str,
) -> StoreResult<Option<(Uuid, String)>> {
    let row = sqlx::query(
        "SELECT i.id, r.id AS run_id FROM routine_runs r JOIN issues i \
           ON i.id = r.linked_issue_id AND i.company_id = r.company_id AND i.origin_run_id = r.id \
         WHERE r.company_id = ? AND r.routine_id = ? AND r.dispatch_fingerprint = ? \
           AND i.status IN ('backlog', 'todo', 'in_progress', 'in_review', 'blocked') \
           AND i.hidden_at IS NULL \
           AND EXISTS (SELECT 1 FROM heartbeat_runs h WHERE h.issue_id = i.id \
             AND h.company_id = i.company_id \
             AND h.status IN ('queued', 'running', 'scheduled_retry')) \
         ORDER BY i.updated_at DESC, i.created_at DESC LIMIT 1",
    )
    .bind(request.company_id.to_string())
    .bind(request.routine_id.to_string())
    .bind(fingerprint.to_owned())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let id = parse_uuid("id", &row.try_get::<String, _>("id")?)?;
    Ok(Some((id, row.try_get("run_id")?)))
}

/// What a trigger says about its last firing (TS `nextResultText`).
fn result_text(status: &str, issue: Option<Uuid>) -> String {
    match (status, issue) {
        ("issue_created", Some(issue)) => format!("Created execution issue {issue}"),
        ("coalesced", _) => "Coalesced into an existing live execution issue".to_owned(),
        ("skipped", _) => "Skipped because a live execution issue already exists".to_owned(),
        ("failed", _) => "Execution failed".to_owned(),
        (other, _) => other.to_owned(),
    }
}

/// How a firing ended.
struct Outcome<'a> {
    run_id: Uuid,
    status: &'a str,
    issue: Option<Uuid>,
    joined: Option<String>,
    failure: Option<String>,
}

/// Save the run, and on the routine and its trigger that it fired.
async fn record_on(
    conn: &mut AnyConnection,
    request: &RoutineDispatch<'_>,
    firing: Option<&Firing>,
    outcome: &Outcome<'_>,
) -> StoreResult<()> {
    let stamp = fmt_time(now());
    let done = outcome.status != "issue_created";
    let payload = match firing {
        Some(firing) => firing.payload.as_ref(),
        None => request.payload,
    };
    sqlx::query(
        "INSERT INTO routine_runs (id, company_id, routine_id, trigger_id, source, status, \
         triggered_at, responsible_user_id, idempotency_key, trigger_payload, linked_issue_id, \
         failure_reason, routine_revision_id, dispatch_fingerprint, coalesced_into_run_id, \
         completed_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(outcome.run_id.to_string())
    .bind(request.company_id.to_string())
    .bind(request.routine_id.to_string())
    .bind(request.trigger_id.map(|id| id.to_string()))
    .bind(request.source.as_str())
    .bind(outcome.status.to_owned())
    .bind(&stamp)
    .bind(firing.and_then(|firing| firing.responsible.clone()))
    .bind(request.idempotency_key.map(str::to_owned))
    .bind(payload.map(Value::to_string))
    .bind(outcome.issue.map(|id| id.to_string()))
    .bind(outcome.failure.clone())
    .bind(
        firing
            .and_then(|firing| firing.revision)
            .map(|id| id.to_string()),
    )
    .bind(firing.map(|firing| firing.fingerprint.clone()))
    .bind(outcome.joined.clone())
    .bind(done.then(|| stamp.clone()))
    .bind(&stamp)
    .bind(&stamp)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE routines SET last_triggered_at = ?, \
         last_enqueued_at = CASE WHEN ? = 1 THEN ? ELSE last_enqueued_at END, updated_at = ? \
         WHERE id = ?",
    )
    .bind(&stamp)
    .bind(i64::from(outcome.issue.is_some()))
    .bind(&stamp)
    .bind(&stamp)
    .bind(request.routine_id.to_string())
    .execute(&mut *conn)
    .await?;
    if let Some(trigger) = request.trigger_id {
        sqlx::query(
            "UPDATE routine_triggers SET last_fired_at = ?, last_result = ?, updated_at = ? \
             WHERE id = ?",
        )
        .bind(&stamp)
        .bind(result_text(outcome.status, outcome.issue))
        .bind(&stamp)
        .bind(trigger.to_string())
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

impl Store {
    /// Fire a routine once. Either all of it is saved, or nothing but a
    /// failed run that says why. A firing that was refused saves nothing.
    pub async fn dispatch_routine(
        &self,
        request: &RoutineDispatch<'_>,
    ) -> Result<DispatchedRoutine, DispatchError> {
        let mut tx = self.begin_tree_write(request.company_id).await?;
        let routine = routine_on(&mut tx, request).await?;
        check_on(&mut tx, request, &routine).await?;
        if let Some(earlier) = earlier_on(&mut tx, request).await? {
            return Ok(earlier);
        }
        let firing = prepare_on(&mut tx, request, routine).await?;
        let made = self.fire_on(&mut tx, request, &firing).await;
        let failure = match made {
            Ok(made) => {
                tx.commit().await?;
                return Ok(made);
            }
            Err(err) => err,
        };
        drop(tx);
        let mut tx = self.begin_write().await?;
        let outcome = Outcome {
            run_id: new_id(),
            status: "failed",
            issue: None,
            joined: None,
            failure: Some(failure.to_string()),
        };
        record_on(&mut tx, request, Some(&firing), &outcome).await?;
        tx.commit().await?;
        Err(failure)
    }

    async fn fire_on(
        &self,
        conn: &mut AnyConnection,
        request: &RoutineDispatch<'_>,
        firing: &Firing,
    ) -> Result<DispatchedRoutine, DispatchError> {
        let assignee = firing.assignee.ok_or(DispatchError::NoAssignee)?;
        let run_id = new_id();
        let policy = firing.routine["concurrencyPolicy"].as_str();
        let live = match policy {
            Some("always_enqueue") => None,
            _ => live_issue_on(conn, request, &firing.fingerprint).await?,
        };
        if let Some((issue, joined)) = live {
            let status = match policy {
                Some("skip_if_active") => "skipped",
                _ => "coalesced",
            };
            let outcome = Outcome {
                run_id,
                status,
                issue: Some(issue),
                joined: Some(joined),
                failure: None,
            };
            record_on(conn, request, Some(firing), &outcome).await?;
            return Ok(DispatchedRoutine {
                run_id,
                issue_id: issue,
                status: status.to_owned(),
                repeated: false,
            });
        }

        let priority = firing.routine["priority"].as_str().unwrap_or_default();
        let new = NewIssue {
            project_id: firing.project,
            goal_id: optional_uuid(&firing.routine, "goalId")?,
            parent_id: optional_uuid(&firing.routine, "parentIssueId")?,
            title: firing.title.clone(),
            description: firing.description.clone(),
            priority: IssuePriority::from_str(priority).unwrap_or(IssuePriority::Medium),
            assignee_agent_id: Some(assignee),
            assignee_user_id: None,
            blocked_by_issue_ids: vec![],
        };
        let creator = IssueCreator {
            user_id: request.by.user_id.clone(),
            agent_id: request.by.agent_id,
            run_id: request.by.run_id,
            // Before the parent task's person.
            responsible_user_id: request.by.user_id.clone(),
            ..IssueCreator::default()
        };
        let responsible = firing.responsible.clone();
        let responsible = responsible.filter(|id| identity_stampable(id));
        let issue_id = new_id();
        Self::create_issue_in_tx(conn, request.company_id, issue_id, &new, &creator, None).await?;
        // Only one open task per origin and fingerprint can be worked on at
        // a time. Where each firing is work of its own, so is its mark.
        let mark = match policy {
            Some("always_enqueue") => format!("{}:{run_id}", firing.fingerprint),
            _ => firing.fingerprint.clone(),
        };
        sqlx::query(
            "UPDATE issues SET origin_kind = 'routine_execution', origin_id = ?, \
             origin_run_id = ?, origin_fingerprint = ?, \
             responsible_user_id = CASE \
               WHEN ? = 1 AND visibility = 'open' AND parent_id IS NULL \
                 THEN COALESCE(?, responsible_user_id) \
               ELSE COALESCE(responsible_user_id, ?) END \
             WHERE id = ?",
        )
        .bind(request.routine_id.to_string())
        .bind(run_id.to_string())
        .bind(mark)
        // An agent starts it for the routine's person, not its own run's,
        // unless what it is on is private.
        .bind(i64::from(request.by.agent_id.is_some()))
        .bind(responsible.clone())
        .bind(responsible)
        .bind(issue_id.to_string())
        .execute(&mut *conn)
        .await?;
        let outcome = Outcome {
            run_id,
            status: "issue_created",
            issue: Some(issue_id),
            joined: None,
            failure: None,
        };
        record_on(conn, request, Some(firing), &outcome).await?;

        let agent = request.by.agent_id.map(|id| id.to_string());
        let person = request.by.user_id.clone();
        let (actor_type, actor_id) = match (&agent, &person) {
            (Some(agent), _) => (Some("agent"), Some(agent.as_str())),
            (None, Some(person)) => (Some("user"), Some(person.as_str())),
            (None, None) => (request.source.automatic().then_some("system"), None),
        };
        let payload = json!({ "routineId": request.routine_id, "routineRunId": run_id });
        let wake = WakeupInput {
            company_id: request.company_id,
            agent_id: assignee,
            issue_id: Some(issue_id),
            source: request.source.as_str(),
            trigger_detail: None,
            payload: &payload,
            idempotency_key: None,
            actor_type,
            actor_id,
        };
        match self
            .enqueue_wakeup_inner(conn, &wake, WakeAdmission::Normal)
            .await
        {
            // Work under a paused task waits with it: the wake-up is saved
            // and comes when that goes on.
            Ok(_) | Err(StoreError::IssuePaused(_)) => {}
            Err(err) => return Err(err.into()),
        }
        Ok(DispatchedRoutine {
            run_id,
            issue_id,
            status: "issue_created".to_owned(),
            repeated: false,
        })
    }

    /// Bring runs in line with their tasks (TS `syncRoutineRunStatusForIssue`):
    /// done completes a run, blocked or cancelled fails it, and going on
    /// after that opens it again.
    pub async fn settle_routine_runs(&self) -> StoreResult<u64> {
        let stamp = fmt_time(now());
        let mut settled = 0;
        for (status, reason, runs, tasks) in [
            ("completed", "NULL", "'issue_created', 'failed'", "= 'done'"),
            (
                "failed",
                "'Execution issue moved to ' || i.status",
                "'issue_created', 'failed'",
                "IN ('blocked', 'cancelled')",
            ),
            (
                "issue_created",
                "NULL",
                "'failed'",
                "IN ('backlog', 'todo', 'in_progress', 'in_review')",
            ),
        ] {
            let task = format!(
                "SELECT {reason} FROM issues i WHERE i.id = routine_runs.linked_issue_id \
                 AND i.company_id = routine_runs.company_id AND i.origin_kind = 'routine_execution' \
                 AND i.origin_run_id = routine_runs.id AND i.status {tasks}"
            );
            // A run that failed for a reason of its own has no task.
            let sql = format!(
                "UPDATE routine_runs SET status = ?, failure_reason = ({task}), \
                 completed_at = CASE WHEN ? = 1 THEN ? END, updated_at = ? \
                 WHERE status IN ('issue_created', 'failed') AND linked_issue_id IS NOT NULL \
                   AND status IN ({runs}) AND EXISTS ({task}) \
                   AND (status <> ? OR COALESCE(failure_reason, '') <> COALESCE(({task}), ''))"
            );
            settled += sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(status)
                .bind(i64::from(status != "issue_created"))
                .bind(&stamp)
                .bind(&stamp)
                .bind(status)
                .execute(self.pool())
                .await?
                .rows_affected();
        }
        Ok(settled)
    }
}
