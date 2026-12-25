//! Making routines and changing their fields (P10 S4, plan
//! `docs/plans/parity/p10-routine-history.md`). Mirrors `create` and
//! `update` of TS `routines.ts`. Every change is saved with its revision
//! in one transaction (`routine_revisions`).

use paperclip_domain::IssuePriority;
use serde_json::{Value, json};
use sqlx::{AnyConnection, Row};
use uuid::Uuid;

use super::issue_privacy::is_member_on;
use super::resource_visibility::ReadScope;
use super::routine_env;
use super::routine_revisions::{append_on, check_places_on, latest_on, snapshot_on};
use super::routine_variables;
use super::workspace_repositories::LOCAL_BOARD;
use super::{
    IssueCreator, Store, StoreError, StoreResult, fmt_time, identity_stampable, new_id, now,
    parse_uuid,
};

/// The next time a schedule fires after another, on the clock of a zone.
pub type NextRun = fn(&str, &str, time::OffsetDateTime) -> Option<time::OffsetDateTime>;

pub struct NewRoutine<'a> {
    pub company_id: Uuid,
    pub title: &'a str,
    pub description: Option<&'a str>,
    pub project_id: Option<Uuid>,
    pub goal_id: Option<Uuid>,
    pub parent_issue_id: Option<Uuid>,
    pub assignee_agent_id: Option<Uuid>,
    pub priority: IssuePriority,
    pub status: &'a str,
    pub folder_id: Option<Uuid>,
    pub concurrency_policy: &'a str,
    pub catch_up_policy: &'a str,
    pub activity_gate_policy: &'a str,
    pub activity_gate_scope: &'a str,
    /// As checked by `routine_variables::parse_definitions`.
    pub variables: &'a [Value],
    /// In the form of `routine_env`.
    pub env: Option<&'a Value>,
}

/// Another environment for a routine.
#[derive(Debug, Clone)]
pub struct EnvChange {
    /// The one that the caller's rights were checked against.
    pub from: Value,
    /// In the form of `routine_env`.
    pub to: Option<Value>,
}

/// New values of a routine. What is `None` stays.
#[derive(Debug, Clone, Default)]
pub struct RoutineChange {
    pub title: Option<String>,
    pub description: Option<Option<String>>,
    pub project_id: Option<Option<Uuid>>,
    pub goal_id: Option<Option<Uuid>>,
    pub parent_issue_id: Option<Option<Uuid>>,
    pub assignee_agent_id: Option<Option<Uuid>>,
    pub folder_id: Option<Option<Uuid>>,
    pub priority: Option<IssuePriority>,
    pub status: Option<String>,
    pub responsible_user_id: Option<String>,
    pub concurrency_policy: Option<String>,
    pub catch_up_policy: Option<String>,
    pub activity_gate_policy: Option<String>,
    pub activity_gate_scope: Option<String>,
    pub variables: Option<Vec<Value>>,
    pub env: Option<EnvChange>,
    /// The one time it runs at, or none at all.
    pub schedule: Option<Option<RoutineSchedule>>,
    /// The revision the caller started from.
    pub base_revision_id: Option<Uuid>,
}

#[derive(Debug, Clone)]
pub struct RoutineSchedule {
    pub cron_expression: String,
    pub timezone: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ChangedRoutine {
    /// None when nothing a revision holds changed.
    pub revision: Option<Value>,
    pub previous_description: String,
    pub previous_responsible: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum RoutineChangeError {
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl From<sqlx::Error> for RoutineChangeError {
    fn from(err: sqlx::Error) -> Self {
        Self::Store(err.into())
    }
}

/// Who a routine works for when nobody is named: whoever makes it, the
/// person its agent acts for, whoever its parent task is for, or the
/// company's default person, else its first owner (TS `resolveRoutineResponsibleUserId`).
pub(crate) async fn default_person_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    parent: Option<&str>,
    by: &IssueCreator,
) -> StoreResult<Option<String>> {
    for person in [&by.user_id, &by.responsible_user_id] {
        if let Some(person) = person.clone().filter(|id| identity_stampable(id)) {
            return Ok(Some(person));
        }
    }
    let of_parent: Option<Option<String>> = sqlx::query_scalar(
        "SELECT COALESCE(responsible_user_id, created_by_user_id) FROM issues \
         WHERE id = ? AND company_id = ?",
    )
    .bind(parent.unwrap_or_default().to_owned())
    .bind(company_id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(person) = of_parent.flatten() {
        return Ok(Some(person));
    }
    let of_company: Option<Option<String>> =
        sqlx::query_scalar("SELECT default_responsible_user_id FROM companies WHERE id = ?")
            .bind(company_id.to_string())
            .fetch_optional(&mut *conn)
            .await?;
    if let Some(person) = of_company.flatten() {
        return Ok(Some(person));
    }
    Ok(sqlx::query_scalar(
        "SELECT principal_id FROM company_memberships WHERE company_id = ? \
         AND principal_type = 'user' AND status = 'active' AND membership_role = 'owner' \
         ORDER BY created_at, id LIMIT 1",
    )
    .bind(company_id.to_string())
    .fetch_optional(&mut *conn)
    .await?)
}

pub(crate) async fn insert_routine_on(
    conn: &mut AnyConnection,
    new: &NewRoutine<'_>,
    responsible: Option<String>,
    by: &IssueCreator,
) -> StoreResult<Uuid> {
    let id = new_id();
    let stamp = fmt_time(now());
    let variables = routine_variables::in_step(new.title, new.description, new.variables)
        .map_err(StoreError::Conflict)?;
    let person = by.user_id.clone().filter(|id| identity_stampable(id));
    let agent = by.agent_id.map(|id| id.to_string());
    sqlx::query(
        "INSERT INTO routines (id, company_id, title, description, project_id, goal_id, \
         parent_issue_id, assignee_agent_id, priority, status, folder_id, responsible_user_id, \
         created_by_agent_id, created_by_user_id, updated_by_agent_id, updated_by_user_id, \
         concurrency_policy, catch_up_policy, activity_gate_policy, activity_gate_scope, \
         variables, env, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(new.company_id.to_string())
    .bind(new.title.to_owned())
    .bind(new.description.map(str::to_owned))
    .bind(new.project_id.map(|id| id.to_string()))
    .bind(new.goal_id.map(|id| id.to_string()))
    .bind(new.parent_issue_id.map(|id| id.to_string()))
    .bind(new.assignee_agent_id.map(|id| id.to_string()))
    .bind(new.priority.as_str())
    .bind(new.status.to_owned())
    .bind(new.folder_id.map(|id| id.to_string()))
    .bind(responsible)
    .bind(agent.clone())
    .bind(person.clone())
    .bind(agent)
    .bind(person)
    .bind(new.concurrency_policy.to_owned())
    .bind(new.catch_up_policy.to_owned())
    .bind(new.activity_gate_policy.to_owned())
    .bind(new.activity_gate_scope.to_owned())
    .bind(Value::from(variables).to_string())
    .bind(new.env.map(Value::to_string))
    .bind(&stamp)
    .bind(&stamp)
    .execute(&mut *conn)
    .await?;
    if let Some(env) = new.env {
        routine_env::bind_on(conn, new.company_id, id, env).await?;
    }
    append_on(conn, id, by, "Created routine").await?;
    Ok(id)
}

/// Whether the caller may read the project or task a routine is in now.
pub(crate) async fn sees_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    scope: &ReadScope,
    field: &str,
    value: &Value,
) -> StoreResult<bool> {
    let place = json!({ field: value });
    match check_places_on(conn, company_id, scope, &place).await {
        Ok(()) => Ok(true),
        Err(StoreError::NotFound(_)) => Ok(false),
        Err(err) => Err(err),
    }
}

/// Give the routine one schedule, or none: every other one is turned off
/// (TS `replaceSchedule`). A restore can turn them on again.
async fn replace_schedule_on(
    conn: &mut AnyConnection,
    routine: &Value,
    schedule: Option<&RoutineSchedule>,
    next_run: NextRun,
    by: &IssueCreator,
) -> Result<(), RoutineChangeError> {
    let id = routine["id"].as_str().unwrap_or_default().to_owned();
    let stamp = fmt_time(now());
    let person = by.user_id.clone().filter(|id| identity_stampable(id));
    let agent = by.agent_id.map(|id| id.to_string());
    let first = sqlx::query(
        "SELECT id, timezone FROM routine_triggers WHERE routine_id = ? AND kind = 'schedule' \
         AND archived = 0 ORDER BY enabled DESC, created_at, id LIMIT 1",
    )
    .bind(id.clone())
    .fetch_optional(&mut *conn)
    .await?;
    let mut keep = None;
    if let Some(schedule) = schedule {
        let mut zone = schedule.timezone.clone();
        if let (None, Some(first)) = (&zone, &first) {
            // One saved without a zone runs in UTC.
            let known = first.try_get::<Option<String>, _>("timezone")?;
            zone = Some(known.unwrap_or_else(|| "UTC".to_owned()));
        }
        if zone.is_none() {
            let saved: Option<Option<String>> = sqlx::query_scalar(
                "SELECT time_zone FROM user_workspace_preferences WHERE user_id = ?",
            )
            .bind(
                routine["responsibleUserId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
            .fetch_optional(&mut *conn)
            .await?;
            zone = saved.flatten();
        }
        let zone = zone.ok_or_else(|| {
            RoutineChangeError::Invalid(
                "Name a time zone for this schedule: the routine has no schedule yet and its \
                 person has no time zone saved"
                    .to_owned(),
            )
        })?;
        let next = next_run(&schedule.cron_expression, &zone, now()).ok_or_else(|| {
            RoutineChangeError::Invalid(
                "invalid cron expression or time zone, or no upcoming fire time".to_owned(),
            )
        })?;
        let trigger = match &first {
            Some(first) => first.try_get::<String, _>("id")?,
            None => {
                let trigger = new_id().to_string();
                sqlx::query(
                    "INSERT INTO routine_triggers (id, company_id, routine_id, kind, \
                     created_by_agent_id, created_by_user_id, created_at, updated_at) \
                     VALUES (?, ?, ?, 'schedule', ?, ?, ?, ?)",
                )
                .bind(trigger.clone())
                .bind(routine["companyId"].as_str().unwrap_or_default().to_owned())
                .bind(id.clone())
                .bind(agent.clone())
                .bind(person.clone())
                .bind(&stamp)
                .bind(&stamp)
                .execute(&mut *conn)
                .await?;
                trigger
            }
        };
        sqlx::query(
            "UPDATE routine_triggers SET enabled = 1, cron_expression = ?, timezone = ?, \
             next_run_at = ?, updated_by_agent_id = ?, updated_by_user_id = ?, updated_at = ? \
             WHERE id = ?",
        )
        .bind(schedule.cron_expression.clone())
        .bind(zone)
        .bind(fmt_time(next))
        .bind(agent.clone())
        .bind(person.clone())
        .bind(&stamp)
        .bind(trigger.clone())
        .execute(&mut *conn)
        .await?;
        keep = Some(trigger);
    }
    sqlx::query(
        "UPDATE routine_triggers SET enabled = 0, updated_by_agent_id = ?, \
         updated_by_user_id = ?, updated_at = ? \
         WHERE routine_id = ? AND kind = 'schedule' AND archived = 0 AND enabled = 1 AND id <> ?",
    )
    .bind(agent)
    .bind(person)
    .bind(&stamp)
    .bind(id)
    .bind(keep.unwrap_or_default())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

impl Store {
    /// Make a routine, in places its maker can open.
    pub async fn add_routine(
        &self,
        new: &NewRoutine<'_>,
        scope: &ReadScope,
        by: &IssueCreator,
    ) -> StoreResult<Value> {
        let mut tx = self.begin_write().await?;
        let places = json!({
            "projectId": new.project_id,
            "goalId": new.goal_id,
            "parentIssueId": new.parent_issue_id,
        });
        check_places_on(&mut tx, new.company_id, scope, &places).await?;
        let parent = new.parent_issue_id.map(|id| id.to_string());
        let person = default_person_on(&mut tx, new.company_id, parent.as_deref(), by).await?;
        let made = json!({ "env": new.env, "responsibleUserId": person });
        routine_env::check_own_secrets(&Value::Null, &made, by)?;
        let id = insert_routine_on(&mut tx, new, person, by).await?;
        tx.commit().await?;
        self.get_routine(id).await
    }

    /// Change a routine. The caller has checked its rights, the agent, the
    /// folder and the schedule's form.
    pub async fn update_routine(
        &self,
        id: Uuid,
        change: &RoutineChange,
        next_run: NextRun,
        scope: &ReadScope,
        by: &IssueCreator,
    ) -> Result<ChangedRoutine, RoutineChangeError> {
        let mut tx = self.begin_write().await?;
        let before = snapshot_on(&mut tx, id).await?;
        let latest = latest_on(&mut tx, id).await?;
        if let Some(base) = change.base_revision_id
            && latest.as_ref().map(|row| &row["id"]) != Some(&json!(base))
        {
            return Err(
                StoreError::Conflict("Routine was updated by someone else".to_owned()).into(),
            );
        }
        let mut routine = before["routine"].clone();
        let text = |row: &Value, field: &str| row[field].as_str().map(str::to_owned);
        let company_id = parse_uuid("company_id", routine["companyId"].as_str().unwrap_or(""))?;

        let mut places = json!({});
        for (field, value) in [
            ("projectId", change.project_id),
            ("goalId", change.goal_id),
            ("parentIssueId", change.parent_issue_id),
        ] {
            let Some(value) = value else { continue };
            // A place the caller cannot see was shown to them as empty, so
            // sending that back does not take the routine out of it.
            if value.is_none()
                && !routine[field].is_null()
                && !sees_on(&mut tx, company_id, scope, field, &routine[field]).await?
            {
                continue;
            }
            places[field] = json!(value);
            routine[field] = json!(value);
        }
        check_places_on(&mut tx, company_id, scope, &places).await?;
        if let Some(title) = &change.title {
            routine["title"] = json!(title);
        }
        if let Some(description) = &change.description {
            routine["description"] = json!(description);
        }
        if let Some(agent) = change.assignee_agent_id {
            routine["assigneeAgentId"] = json!(agent);
        }
        if let Some(priority) = change.priority {
            routine["priority"] = json!(priority.as_str());
        }
        if let Some(status) = &change.status {
            routine["status"] = json!(status);
        }
        // Nobody would do its work.
        if routine["assigneeAgentId"].is_null() && routine["status"] == "active" {
            if change.status.is_some() {
                return Err(RoutineChangeError::Invalid(
                    "Default agent required".to_owned(),
                ));
            }
            if change.assignee_agent_id.is_some() {
                routine["status"] = json!("paused");
            }
        }
        if let Some(person) = &change.responsible_user_id {
            if !is_member_on(&mut tx, company_id, person).await? {
                return Err(RoutineChangeError::Invalid(
                    "Responsible user must be an active company member".to_owned(),
                ));
            }
            routine["responsibleUserId"] = json!(person);
        } else if routine["responsibleUserId"].is_null() {
            let parent = text(&routine, "parentIssueId");
            let person = default_person_on(&mut tx, company_id, parent.as_deref(), by).await?;
            routine["responsibleUserId"] = json!(person);
        }

        if let Some(policy) = &change.concurrency_policy {
            routine["concurrencyPolicy"] = json!(policy);
        }
        if let Some(policy) = &change.catch_up_policy {
            routine["catchUpPolicy"] = json!(policy);
        }
        if let Some(policy) = &change.activity_gate_policy {
            routine["activityGatePolicy"] = json!(policy);
        }
        if let Some(scope) = &change.activity_gate_scope {
            routine["activityGateScope"] = json!(scope);
        }
        let known = routine["variables"].as_array().cloned().unwrap_or_default();
        let variables = routine_variables::in_step(
            routine["title"].as_str().unwrap_or_default(),
            routine["description"].as_str(),
            change.variables.as_ref().unwrap_or(&known),
        )
        .map_err(RoutineChangeError::Invalid)?;
        routine["variables"] = json!(variables);
        if let Some(env) = &change.env {
            if routine["env"] != env.from {
                return Err(
                    StoreError::Conflict("Routine was updated by someone else".to_owned()).into(),
                );
            }
            routine["env"] = json!(env.to);
        }
        routine_env::check_own_secrets(&before["routine"], &routine, by)?;

        sqlx::query(
            "UPDATE routines SET title = ?, description = ?, project_id = ?, goal_id = ?, \
             parent_issue_id = ?, assignee_agent_id = ?, priority = ?, status = ?, \
             responsible_user_id = ?, concurrency_policy = ?, catch_up_policy = ?, \
             activity_gate_policy = ?, activity_gate_scope = ?, variables = ?, env = ?, \
             updated_by_agent_id = ?, updated_by_user_id = ?, updated_at = ? WHERE id = ?",
        )
        .bind(text(&routine, "title"))
        .bind(text(&routine, "description"))
        .bind(text(&routine, "projectId"))
        .bind(text(&routine, "goalId"))
        .bind(text(&routine, "parentIssueId"))
        .bind(text(&routine, "assigneeAgentId"))
        .bind(text(&routine, "priority"))
        .bind(text(&routine, "status"))
        .bind(text(&routine, "responsibleUserId"))
        .bind(text(&routine, "concurrencyPolicy"))
        .bind(text(&routine, "catchUpPolicy"))
        .bind(text(&routine, "activityGatePolicy"))
        .bind(text(&routine, "activityGateScope"))
        .bind(routine["variables"].to_string())
        .bind(
            Some(&routine["env"])
                .filter(|env| !env.is_null())
                .map(Value::to_string),
        )
        .bind(by.agent_id.map(|id| id.to_string()))
        .bind(by.user_id.clone().filter(|id| identity_stampable(id)))
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        if change.env.is_some() {
            routine_env::bind_on(&mut tx, company_id, id, &routine["env"]).await?;
        }
        let mut moved = 0;
        if let Some(folder) = change.folder_id {
            let folder = folder.map(|id| id.to_string());
            moved = sqlx::query(
                "UPDATE routines SET folder_id = ? \
                 WHERE id = ? AND COALESCE(folder_id, '') <> COALESCE(?, '')",
            )
            .bind(folder.clone())
            .bind(id.to_string())
            .bind(folder)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        if let Some(schedule) = &change.schedule {
            replace_schedule_on(&mut tx, &routine, schedule.as_ref(), next_run, by).await?;
        }
        let scheduled: Option<String> = sqlx::query_scalar(
            "SELECT id FROM routine_triggers WHERE routine_id = ? AND kind = 'schedule' \
             AND enabled = 1 AND archived = 0 LIMIT 1",
        )
        .bind(id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        if scheduled.is_some() {
            routine_variables::check_schedulable(&variables)
                .map_err(RoutineChangeError::Invalid)?;
        }

        let mut changed = ChangedRoutine {
            revision: None,
            previous_description: text(&before["routine"], "description").unwrap_or_default(),
            previous_responsible: text(&before["routine"], "responsibleUserId"),
        };
        if latest.is_none() || snapshot_on(&mut tx, id).await? != before {
            changed.revision = Some(append_on(&mut tx, id, by, "Updated routine").await?);
        } else if moved == 0 {
            // Nothing changed: not even the time it was changed at.
            return Ok(changed);
        }
        tx.commit().await?;
        Ok(changed)
    }

    /// Whether this person directed a run of this agent: they wrote a
    /// message that woke it, or its own task is one they made and no agent
    /// asked for the run (TS `agentRunDirectedByPerson`, which does not
    /// look at who asked). A run also works for people nobody
    /// asked, such as a routine's person or the company's default; it does
    /// not borrow their rights. Only the task the run is bound to counts,
    /// not one its context names. The local operator is [`LOCAL_BOARD`].
    pub async fn run_directed_by(
        &self,
        company_id: Uuid,
        agent_id: Uuid,
        run_id: Uuid,
        person: &str,
    ) -> StoreResult<bool> {
        // A task that the local operator makes names nobody.
        let made = match person {
            LOCAL_BOARD => {
                "COALESCE(i.created_by_user_id, ?) = 'local-board' \
                 AND i.created_by_agent_id IS NULL \
                 AND i.origin_kind IN ('manual', 'responsibility_dashboard')"
            }
            _ => "i.created_by_user_id = ?",
        };
        let sql = format!(
            "SELECT r.id FROM heartbeat_runs r \
             WHERE r.id = ? AND r.company_id = ? AND r.agent_id = ? \
               AND r.status = 'running' AND ( \
               (EXISTS (SELECT 1 FROM issues i WHERE i.id = r.issue_id \
                 AND i.company_id = r.company_id AND {made}) \
               AND NOT EXISTS (SELECT 1 FROM agent_wakeup_requests w \
                 WHERE w.id = r.wakeup_request_id AND w.requested_by_actor_type = 'agent')) \
               OR EXISTS (SELECT 1 FROM queued_comments q JOIN issue_comments c \
                 ON c.id = q.comment_id AND c.company_id = q.company_id \
                 WHERE q.company_id = r.company_id AND q.queue_id = r.wakeup_request_id \
                   AND c.author_user_id = ?))"
        );
        let found: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(run_id.to_string())
            .bind(company_id.to_string())
            .bind(agent_id.to_string())
            .bind(person.to_owned())
            .bind(person.to_owned())
            .fetch_optional(self.pool())
            .await?;
        Ok(found.is_some())
    }

    /// The triggers a routine has now, oldest first.
    pub async fn list_routine_triggers(&self, routine_id: Uuid) -> StoreResult<Vec<Value>> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM routine_triggers WHERE routine_id = ? AND archived = 0 \
             ORDER BY created_at, id",
        )
        .bind(routine_id.to_string())
        .fetch_all(self.pool())
        .await?;
        let mut triggers = Vec::with_capacity(ids.len());
        for id in ids {
            let trigger = self.get_routine_trigger(parse_uuid("id", &id)?).await?;
            triggers.extend(trigger.map(|trigger| trigger.shown));
        }
        Ok(triggers)
    }
}
