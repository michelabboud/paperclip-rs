//! Firing a routine (P10 S5a, plan
//! `docs/plans/parity/p10-routine-history.md`): its run, the task and the
//! agent's wake-up in one transaction. Mirrors TS `dispatchRoutineRun` and
//! `routine-run-status.ts`.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use paperclip_domain::IssuePriority;
use serde_json::{Value, json};
use sqlx::{AnyConnection, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use super::resource_visibility::{ReadScope, privacy_root_under, run_source_issue_on};
use super::routine_env::words_mark_on;
use super::routine_revisions::{check_places_on, latest_on};
use super::routine_variables::{self, Values};
use super::tree_control::owe_run_on;
use super::{
    IssueCreator, NewIssue, Store, StoreError, StoreResult, WakeAdmission, WakeupInput, fmt_time,
    identity_stampable, new_id, now, p10_canonical, p10_sha256_hex, parse_uuid,
};

/// Why a schedule that waits for something to happen started nothing.
pub const NO_ACTIVITY: &str = "no_external_activity";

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
    /// task is theirs.
    pub by: &'a IssueCreator,
    /// The run an agent starts it from. What that hands on stays under the
    /// private task it is on, or is refused.
    pub from_run: Option<Uuid>,
    /// Words of the sender's to go under the description, as data.
    pub note: Option<&'a str>,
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
    NotActive(String),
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
#[derive(Default)]
struct Firing {
    routine: Value,
    title: String,
    description: Option<String>,
    payload: Option<Value>,
    assignee: Option<Uuid>,
    project: Option<Uuid>,
    revision: Option<Uuid>,
    responsible: Option<String>,
    /// Nobody but the routine's person had a say in what this run does.
    own_words: bool,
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
        return Err(DispatchError::NotActive("Routine is archived".to_owned()));
    }
    let automatic = request.source.automatic();
    let off = || DispatchError::NotActive("routine trigger is not active".to_owned());
    let Some(trigger) = request.trigger_id else {
        return match automatic {
            true => Err(off()),
            false => Ok(()),
        };
    };
    let on: Option<i64> = sqlx::query_scalar(
        "SELECT CASE WHEN setup_pending = 0 THEN enabled ELSE 0 END FROM routine_triggers \
         WHERE id = ? AND routine_id = ? AND archived = 0",
    )
    .bind(trigger.to_string())
    .bind(request.routine_id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    match on {
        None => Err(StoreError::NotFound("Routine trigger not found".to_owned()).into()),
        Some(1) if !automatic || routine["status"] == "active" => Ok(()),
        Some(_) => Err(off()),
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
        let template = routine[field].as_str().unwrap_or_default();
        routine_variables::fill(template, &values, stamp).map_err(DispatchError::Invalid)
    };
    let title = fill("title")?;
    let description = [
        fill("description")?,
        request.note.unwrap_or_default().into(),
    ];
    let description = description
        .into_iter()
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let description = Some(description).filter(|text| !text.is_empty());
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
    let theirs = latest["responsibleUserId"].as_str();
    let theirs = theirs.or_else(|| routine["responsibleUserId"].as_str());
    let own_words = theirs.is_some()
        && (request.source == RoutineSource::Schedule || person.as_deref() == theirs);
    let responsible = person.filter(|id| identity_stampable(id));
    let responsible = responsible.or_else(|| theirs.map(str::to_owned));
    let assignee = match request.assignee_agent_id {
        Some(agent) => Some(agent),
        None => optional_uuid(&routine, "assigneeAgentId")?,
    };
    // They may have gone since it was given to them.
    if let Some(agent) = assignee {
        check_agent_on(conn, request.company_id, agent).await?;
    }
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
        "createdByRunId": request.from_run,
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
        own_words,
        fingerprint,
    })
}

/// The open task of the same work that an agent is on, is about to be, or
/// will be when a pause above it is lifted.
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
             AND (h.status IN ('queued', 'running', 'scheduled_retry') \
               OR (h.tree_pause_resumed_at IS NULL AND EXISTS (SELECT 1 FROM issue_tree_holds t \
                 WHERE t.id = h.tree_pause_hold_id AND t.status = 'active')))) \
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

/// What a trigger says about its last firing (TS `nextResultText`). Not
/// which task it made: not everyone who sees the trigger may know.
fn result_text(status: &str) -> &str {
    match status {
        "issue_created" => "Created execution issue",
        "coalesced" => "Coalesced into an existing live execution issue",
        "skipped" => "Skipped because a live execution issue already exists",
        "failed" => "Execution failed",
        other => other,
    }
}

/// How a firing ended.
struct Outcome<'a> {
    run_id: Uuid,
    status: &'a str,
    issue: Option<Uuid>,
    joined: Option<String>,
    failure: Option<String>,
    /// See `routine_env::words_mark_on`.
    own_words: Option<String>,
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
         completed_at, own_words_mark, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
    .bind(
        firing
            .map(|firing| firing.fingerprint.clone())
            .filter(|mark| !mark.is_empty()),
    )
    .bind(outcome.joined.clone())
    .bind(done.then(|| stamp.clone()))
    .bind(outcome.own_words.clone())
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
        .bind(match outcome.failure.as_deref() {
            Some(NO_ACTIVITY) => "Skipped because nothing happened since the last run".to_owned(),
            _ => result_text(outcome.status).to_owned(),
        })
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
            // Asked for something that cannot be: nothing went wrong.
            Err(err @ DispatchError::Invalid(_)) => return Err(err),
            Err(err) => err,
        };
        drop(tx);
        if let Err(err) = self.save_failed(request, &firing, &failure).await {
            tracing::error!(
                routine_id = %request.routine_id, error = %err,
                "a failed routine run could not be saved"
            );
        }
        Err(failure)
    }

    /// Save that a routine came due but was not started, and why. The
    /// request's payload is kept as what is known about it.
    pub async fn skip_routine(
        &self,
        request: &RoutineDispatch<'_>,
        reason: &str,
    ) -> Result<Uuid, DispatchError> {
        let mut tx = self.begin_write().await?;
        let routine = routine_on(&mut tx, request).await?;
        check_on(&mut tx, request, &routine).await?;
        let latest = latest_on(&mut tx, request.routine_id)
            .await?
            .unwrap_or_default();
        let firing = Firing {
            payload: request.payload.cloned(),
            revision: optional_uuid(&latest, "id")?,
            responsible: routine["responsibleUserId"].as_str().map(str::to_owned),
            ..Firing::default()
        };
        let outcome = Outcome {
            run_id: new_id(),
            status: "skipped",
            issue: None,
            joined: None,
            failure: Some(reason.to_owned()),
            own_words: None,
        };
        record_on(&mut tx, request, Some(&firing), &outcome).await?;
        tx.commit().await?;
        Ok(outcome.run_id)
    }

    async fn save_failed(
        &self,
        request: &RoutineDispatch<'_>,
        firing: &Firing,
        failure: &DispatchError,
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let outcome = Outcome {
            run_id: new_id(),
            status: "failed",
            issue: None,
            joined: None,
            failure: Some(failure.told()),
            own_words: None,
        };
        record_on(&mut tx, request, Some(firing), &outcome).await?;
        tx.commit().await?;
        Ok(())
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
                own_words: None,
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
        self.keep_private_on(conn, request, issue_id).await?;
        // Only one open task per origin and mark can be worked on at a time.
        // The lock above already keeps firings apart, so each has its own:
        // an older task that somebody answers must not wait for this one.
        let mark = format!("{}:{run_id}", firing.fingerprint);
        sqlx::query(
            "UPDATE issues SET status = 'todo', origin_kind = 'routine_execution', origin_id = ?, \
             origin_run_id = ?, origin_fingerprint = ?, \
             responsible_user_id = CASE \
               WHEN ? = 1 AND visibility = 'open' \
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
        let own_words = if firing.own_words {
            Some(words_mark_on(conn, issue_id).await?)
        } else {
            None
        };
        let outcome = Outcome {
            run_id,
            status: "issue_created",
            issue: Some(issue_id),
            joined: None,
            failure: None,
            own_words,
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
            // An agent that nobody starts finds the task by itself.
            Ok(_) | Err(StoreError::NotStartedByOthers) => {}
            // Work under a paused task waits with it.
            Err(StoreError::IssuePaused(gate)) => {
                owe_run_on(conn, request.company_id, assignee, issue_id, &gate).await?;
            }
            Err(err) => return Err(err.into()),
        }
        Ok(DispatchedRoutine {
            run_id,
            issue_id,
            status: "issue_created".to_owned(),
            repeated: false,
        })
    }

    /// Refuse a task that would show others what its maker knows from a
    /// private one.
    async fn keep_private_on(
        &self,
        conn: &mut AnyConnection,
        request: &RoutineDispatch<'_>,
        issue_id: Uuid,
    ) -> Result<(), DispatchError> {
        let Some(run) = request.from_run else {
            return Ok(());
        };
        let Some(source) = run_source_issue_on(conn, request.company_id, run).await? else {
            return Ok(());
        };
        let Some(root) = privacy_root_under(conn, request.company_id, source).await? else {
            return Ok(());
        };
        // Under the same task, and not in a private project of its own:
        // the members of that can read what is in it.
        let kept: Option<String> = sqlx::query_scalar(
            "SELECT i.id FROM issues i WHERE i.id = ? AND i.privacy_root_issue_id = ? \
             AND NOT EXISTS (SELECT 1 FROM projects p WHERE p.id = i.project_id \
               AND p.visibility <> 'open' AND p.id <> COALESCE( \
                 (SELECT s.project_id FROM issues s WHERE s.id = ?), ''))",
        )
        .bind(issue_id.to_string())
        .bind(root)
        .bind(source.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        if kept.is_some() {
            return Ok(());
        }
        Err(DispatchError::Invalid(
            "You are on a private task, and this routine works in a place that others can read"
                .to_owned(),
        ))
    }

    /// Bring runs in line with their tasks that changed since then, or with
    /// all (TS `syncRoutineRunStatusForIssue`): done completes a run,
    /// blocked or cancelled fails it, and going on after that opens it
    /// again. Only reads when there is nothing to do.
    pub async fn settle_routine_runs(&self, since: Option<OffsetDateTime>) -> StoreResult<u64> {
        // A run that failed for a reason of its own has no task.
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT r.id, r.status, i.status FROM issues i CROSS JOIN routine_runs r \
             WHERE i.origin_kind = 'routine_execution' AND i.updated_at >= ? \
               AND r.id = i.origin_run_id AND r.company_id = i.company_id \
               AND r.linked_issue_id = i.id AND CASE \
                 WHEN i.status = 'done' THEN r.status IN ('issue_created', 'failed') \
                 WHEN i.status IN ('blocked', 'cancelled') THEN \
                   r.status IN ('issue_created', 'completed') OR (r.status = 'failed' \
                     AND COALESCE(r.failure_reason, '') <> 'Execution issue moved to ' || i.status) \
                 ELSE r.status = 'failed' END",
        )
        .bind(since.map_or_else(String::new, fmt_time))
        .fetch_all(self.pool())
        .await?;
        let stamp = fmt_time(now());
        let mut settled = 0;
        for (run, was, task) in rows {
            let (status, reason) = match task.as_str() {
                "done" => ("completed", None),
                "blocked" | "cancelled" => {
                    ("failed", Some(format!("Execution issue moved to {task}")))
                }
                _ => ("issue_created", None),
            };
            settled += sqlx::query(
                "UPDATE routine_runs SET status = ?, failure_reason = ?, completed_at = ?, \
                 updated_at = ? WHERE id = ? AND status = ?",
            )
            .bind(status)
            .bind(reason)
            .bind((status != "issue_created").then(|| stamp.clone()))
            .bind(&stamp)
            .bind(run)
            .bind(was)
            .execute(self.pool())
            .await?
            .rows_affected();
        }
        Ok(settled)
    }

    /// Whether a routine may be given to this agent (TS
    /// `assertAssignableAgent`): one that takes work, under managers who
    /// are all still there.
    pub async fn check_routine_agent(
        &self,
        company_id: Uuid,
        agent_id: Uuid,
    ) -> Result<(), DispatchError> {
        let mut conn = self.pool().acquire().await?;
        check_agent_on(&mut conn, company_id, agent_id).await
    }
}

async fn check_agent_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    agent_id: Uuid,
) -> Result<(), DispatchError> {
    let refuse = |why: &str| {
        let why = format!("Cannot assign routines to {why}");
        Err(DispatchError::NotActive(why))
    };
    let rows: Vec<(String, String, Option<String>)> =
        sqlx::query_as("SELECT id, status, reports_to FROM agents WHERE company_id = ?")
            .bind(company_id.to_string())
            .fetch_all(&mut *conn)
            .await?;
    let agents: HashMap<&str, (&str, Option<&str>)> = rows
        .iter()
        .map(|(id, status, above)| (id.as_str(), (status.as_str(), above.as_deref())))
        .collect();
    let agent = agent_id.to_string();
    let Some((status, mut above)) = agents.get(agent.as_str()).copied() else {
        return Err(DispatchError::Invalid(
            "Assignee agent not found".to_owned(),
        ));
    };
    match status {
        "pending_approval" => return refuse("pending approval agents"),
        "terminated" => return refuse("terminated agents"),
        "active" | "paused" | "idle" | "running" | "error" => {}
        _ => return refuse("agents with an unsupported lifecycle status"),
    }
    let mut seen = HashSet::from([agent.as_str()]);
    while let Some(id) = above {
        match agents.get(id) {
            Some((status, next)) if *status != "terminated" && seen.insert(id) => above = *next,
            _ => return refuse("agents with an invalid org chain"),
        }
    }
    Ok(())
}

impl DispatchError {
    /// What someone who sees the routine is told about it. Trouble with the
    /// database is for the log.
    pub fn told(&self) -> String {
        match self {
            Self::Store(StoreError::Conflict(why) | StoreError::NotFound(why)) => why.clone(),
            Self::Store(_) => "The run could not be saved".to_owned(),
            other => other.to_string(),
        }
    }
}
