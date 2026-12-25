//! The history of a routine (P10, plan
//! `docs/plans/parity/p10-routine-history.md`). Every change to a routine
//! or its triggers saves the whole of it as a revision, in the same
//! transaction. Mirrors TS `routine-revision-writes.ts` and
//! `routines.ts:572-639`, `:981-1012`.

use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};

use sqlx::any::AnyRow;
use sqlx::{AnyConnection, Row};
use uuid::Uuid;

use super::resource_visibility::{ReadScope, project_read_condition, readable_issue_ids_on};
use super::routine_changes::sees_on;
use super::routine_env;
use super::{
    IssueCreator, Store, StoreError, StoreResult, fmt_time, identity_stampable, new_id, now,
    parse_uuid,
};

/// TS `MAX_ROUTINE_REVISIONS`.
const MAX_REVISIONS: i64 = 100;

const COLUMNS: &str = "id, company_id, routine_id, revision_number, title, snapshot, \
     change_summary, restored_from_revision_id, created_by_agent_id, created_by_user_id, \
     created_by_run_id, responsible_user_id, created_at";

/// A new trigger of a routine.
#[derive(Debug, Clone, Default)]
pub struct NewRoutineTrigger<'a> {
    pub kind: &'a str,
    pub label: Option<&'a str>,
    /// Made turned off.
    pub disabled: bool,
    /// Made to be tested first.
    pub setup_pending: bool,
    pub cron_expression: Option<&'a str>,
    pub timezone: Option<&'a str>,
    pub next_run_at: Option<time::OffsetDateTime>,
    pub public_id: Option<&'a str>,
    pub secret: TriggerSecret,
    pub replay_window_sec: Option<i64>,
    pub signing_mode: Option<&'a str>,
}

/// What a webhook trigger checks its callers with.
#[derive(Debug, Clone, Default)]
pub enum TriggerSecret {
    #[default]
    None,
    /// A secret of the company, which others may use too.
    Company(Uuid),
    /// One made for this trigger, kept with it.
    Own(SealedSecret),
}

/// The encrypted secret of one trigger. The caller made the value and
/// shows it once.
#[derive(Clone)]
pub struct SealedSecret(pub String);

impl std::fmt::Debug for SealedSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SealedSecret(..)")
    }
}

/// A trigger as whoever manages its routine sees it.
#[derive(Debug, Clone)]
pub struct RoutineTrigger {
    pub id: Uuid,
    pub company_id: Uuid,
    pub routine_id: Uuid,
    pub kind: String,
    pub public_id: Option<String>,
    pub enabled: bool,
    pub cron_expression: Option<String>,
    pub shown: Value,
}

/// Changes to a trigger. The caller has checked them against its kind.
#[derive(Debug, Clone, Default)]
pub struct RoutineTriggerUpdate {
    pub label: Option<Option<String>>,
    pub enabled: Option<bool>,
    pub archived: Option<bool>,
    /// Start or finish testing a webhook.
    pub setup_pending: Option<bool>,
    pub cron_expression: Option<String>,
    pub timezone: Option<String>,
    /// Given along with a new schedule, or when turned on again.
    pub next_run_at: Option<time::OffsetDateTime>,
    pub signing_mode: Option<String>,
    pub replay_window_sec: Option<i64>,
}

/// Which revision to go back to, and what the store cannot make itself.
pub struct RoutineRestore<'a> {
    pub company_id: Uuid,
    pub routine_id: Uuid,
    pub revision_id: Uuid,
    /// Whoever restores must be able to read where the routine worked.
    pub scope: &'a ReadScope,
    /// The environment that their rights were checked against.
    pub env_from: &'a Value,
    /// One new secret for each webhook of the revision, by trigger ID.
    /// Only a webhook that was deleted since takes its one.
    pub secrets: &'a HashMap<Uuid, SealedSecret>,
    pub next_run: super::routine_changes::NextRun,
}

#[derive(Debug, Clone)]
pub struct RestoredRoutine {
    pub revision: Value,
    pub restored_number: i64,
    pub previous_description: String,
    /// Webhooks made anew: trigger ID and public ID.
    pub new_webhooks: Vec<(Uuid, String)>,
}

fn stored_json(row: &AnyRow, column: &str) -> StoreResult<Value> {
    let raw: Option<String> = row.try_get(column)?;
    match raw {
        None => Ok(Value::Null),
        Some(raw) => serde_json::from_str(&raw)
            .map_err(|err| StoreError::InvalidData(column.to_owned(), err.to_string())),
    }
}

fn revision_from(row: &AnyRow) -> StoreResult<Value> {
    let text = |column: &str| row.try_get::<Option<String>, _>(column);
    let snapshot = stored_json(row, "snapshot")?;
    Ok(json!({
        "id": text("id")?,
        "companyId": text("company_id")?,
        "routineId": text("routine_id")?,
        "revisionNumber": row.try_get::<i64, _>("revision_number")?,
        "title": text("title")?,
        "description": snapshot["routine"]["description"],
        "snapshot": snapshot,
        "changeSummary": text("change_summary")?,
        "restoredFromRevisionId": text("restored_from_revision_id")?,
        "createdByAgentId": text("created_by_agent_id")?,
        "createdByUserId": text("created_by_user_id")?,
        "createdByRunId": text("created_by_run_id")?,
        "responsibleUserId": text("responsible_user_id")?,
        "createdAt": text("created_at")?,
    }))
}

/// The routine and its triggers as they are now (TS snapshot version 1).
/// It never holds a webhook secret, nor which one is used.
pub(crate) async fn snapshot_on(conn: &mut AnyConnection, routine_id: Uuid) -> StoreResult<Value> {
    let row = sqlx::query(
        "SELECT id, company_id, project_id, goal_id, parent_issue_id, title, description, \
         assignee_agent_id, priority, status, concurrency_policy, catch_up_policy, \
         activity_gate_policy, activity_gate_scope, variables, env, responsible_user_id \
         FROM routines WHERE id = ?",
    )
    .bind(routine_id.to_string())
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| StoreError::NotFound(format!("routine {routine_id}")))?;
    let text = |column: &str| row.try_get::<Option<String>, _>(column);
    let routine = json!({
        "id": text("id")?,
        "companyId": text("company_id")?,
        "projectId": text("project_id")?,
        "goalId": text("goal_id")?,
        "parentIssueId": text("parent_issue_id")?,
        "title": text("title")?,
        "description": text("description")?,
        "assigneeAgentId": text("assignee_agent_id")?,
        "priority": text("priority")?,
        "status": text("status")?,
        "concurrencyPolicy": text("concurrency_policy")?,
        "catchUpPolicy": text("catch_up_policy")?,
        "activityGatePolicy": text("activity_gate_policy")?,
        "activityGateScope": text("activity_gate_scope")?,
        "variables": stored_json(&row, "variables")?,
        "env": stored_json(&row, "env")?,
        "responsibleUserId": text("responsible_user_id")?,
    });
    let rows = sqlx::query(
        "SELECT t.id, t.setup_pending, t.kind, t.label, t.enabled, t.cron_expression, \
         t.timezone, t.public_id, t.signing_mode, t.replay_window_sec \
         FROM routine_triggers t JOIN routines r ON r.id = t.routine_id \
           AND r.company_id = t.company_id \
         WHERE r.id = ? AND t.archived = 0 ORDER BY t.created_at, t.id",
    )
    .bind(routine_id.to_string())
    .fetch_all(&mut *conn)
    .await?;
    let mut triggers = Vec::with_capacity(rows.len());
    for row in &rows {
        let text = |column: &str| row.try_get::<Option<String>, _>(column);
        triggers.push(json!({
            "id": text("id")?,
            "setupPending": row.try_get::<i64, _>("setup_pending")? != 0,
            "kind": text("kind")?,
            "label": text("label")?,
            "enabled": row.try_get::<i64, _>("enabled")? != 0,
            "cronExpression": text("cron_expression")?,
            "timezone": text("timezone")?,
            "publicId": text("public_id")?,
            "signingMode": text("signing_mode")?,
            "replayWindowSec": row.try_get::<Option<i64>, _>("replay_window_sec")?,
        }));
    }
    Ok(json!({ "version": 1, "routine": routine, "triggers": triggers }))
}

async fn trigger_on(conn: &mut AnyConnection, id: Uuid) -> StoreResult<Option<RoutineTrigger>> {
    let row = sqlx::query(
        "SELECT id, company_id, routine_id, kind, label, enabled, archived, cron_expression, \
         timezone, next_run_at, last_fired_at, public_id, signing_mode, last_result, \
         replay_window_sec, last_rotated_at, setup_pending, last_webhook_delivery, \
         created_at, updated_at FROM routine_triggers WHERE id = ?",
    )
    .bind(id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let text = |column: &str| row.try_get::<Option<String>, _>(column);
    let uuid = |column: &str| parse_uuid(column, &text(column)?.unwrap_or_default());
    let enabled = row.try_get::<i64, _>("enabled")? != 0;
    Ok(Some(RoutineTrigger {
        id: uuid("id")?,
        company_id: uuid("company_id")?,
        routine_id: uuid("routine_id")?,
        kind: text("kind")?.unwrap_or_default(),
        public_id: text("public_id")?,
        enabled,
        cron_expression: text("cron_expression")?,
        shown: json!({
            "id": text("id")?,
            "companyId": text("company_id")?,
            "routineId": text("routine_id")?,
            "kind": text("kind")?,
            "label": text("label")?,
            "enabled": enabled,
            "archived": row.try_get::<i64, _>("archived")? != 0,
            "cronExpression": text("cron_expression")?,
            "timezone": text("timezone")?,
            "nextRunAt": text("next_run_at")?,
            "lastFiredAt": text("last_fired_at")?,
            "publicId": text("public_id")?,
            "signingMode": text("signing_mode")?,
            "lastResult": text("last_result")?,
            "replayWindowSec": row.try_get::<Option<i64>, _>("replay_window_sec")?,
            "lastRotatedAt": text("last_rotated_at")?,
            "setupPending": row.try_get::<i64, _>("setup_pending")? != 0,
            "lastWebhookDelivery": stored_json(&row, "last_webhook_delivery")?,
            "createdAt": text("created_at")?,
            "updatedAt": text("updated_at")?,
        }),
    }))
}

/// Whether a trigger can be tested as it will be after this change.
async fn check_testable_on(
    conn: &mut AnyConnection,
    trigger: &RoutineTrigger,
    change: &RoutineTriggerUpdate,
) -> StoreResult<()> {
    let refuse = |why: &str| Err(StoreError::Conflict(why.to_owned()));
    let archived = trigger.shown["archived"] == true;
    if change.archived.unwrap_or(archived) {
        return refuse("This webhook was removed");
    }
    if !change.enabled.unwrap_or(trigger.enabled) {
        return refuse("Turn the webhook on before testing it");
    }
    let status: String = sqlx::query_scalar("SELECT status FROM routines WHERE id = ?")
        .bind(trigger.routine_id.to_string())
        .fetch_one(&mut *conn)
        .await?;
    if status == "archived" {
        return refuse("This routine is archived");
    }
    Ok(())
}

/// Refuse a restore into work its caller cannot open, or that is gone.
/// Both answer the same.
pub(crate) async fn check_places_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    scope: &ReadScope,
    routine: &Value,
) -> StoreResult<()> {
    let named = |field: &str| {
        let id = routine[field].as_str();
        id.map(|id| parse_uuid(field, id)).transpose()
    };
    if let Some(project) = named("projectId")? {
        let readable = project_read_condition("p", scope);
        let sql = format!(
            "SELECT p.id FROM projects p WHERE p.id = ? AND p.company_id = ? AND {}",
            readable.sql
        );
        let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql))
            .bind(project.to_string())
            .bind(company_id.to_string());
        for value in readable.binds {
            query = query.bind(value);
        }
        if query.fetch_optional(&mut *conn).await?.is_none() {
            return Err(StoreError::NotFound("Project not found".to_owned()));
        }
    }
    if let Some(parent) = named("parentIssueId")? {
        let ids = BTreeSet::from([parent]);
        if readable_issue_ids_on(conn, company_id, scope, &ids)
            .await?
            .is_empty()
        {
            return Err(StoreError::NotFound("Parent issue not found".to_owned()));
        }
    }
    if let Some(goal) = named("goalId")? {
        let found: Option<String> =
            sqlx::query_scalar("SELECT id FROM goals WHERE id = ? AND company_id = ?")
                .bind(goal.to_string())
                .bind(company_id.to_string())
                .fetch_optional(&mut *conn)
                .await?;
        if found.is_none() {
            return Err(StoreError::NotFound("Goal not found".to_owned()));
        }
    }
    Ok(())
}

/// Put one trigger back as the revision has it. Returns the public ID of
/// a webhook that had to be made anew.
async fn restore_trigger_on(
    conn: &mut AnyConnection,
    restore: &RoutineRestore<'_>,
    trigger: &Value,
    by: &IssueCreator,
) -> StoreResult<Option<(Uuid, String)>> {
    let text = |field: &str| trigger[field].as_str().map(str::to_owned);
    let id = parse_uuid("trigger id", trigger["id"].as_str().unwrap_or_default())?;
    let kind = text("kind").unwrap_or_default();
    let (schedule, webhook) = (kind == "schedule", kind == "webhook");
    let person = by.user_id.clone().filter(|id| identity_stampable(id));
    let agent = by.agent_id.map(|id| id.to_string());
    let stamp = fmt_time(now());
    let exists: Option<String> =
        sqlx::query_scalar("SELECT id FROM routine_triggers WHERE id = ? AND routine_id = ?")
            .bind(id.to_string())
            .bind(restore.routine_id.to_string())
            .fetch_optional(&mut *conn)
            .await?;
    let mut made = None;
    if exists.is_none() {
        let mut secret = None;
        if webhook {
            secret = Some(restore.secrets.get(&id).ok_or_else(|| {
                StoreError::InvalidData("trigger".to_owned(), "no new secret given".to_owned())
            })?);
            made = Some((id, format!("rt_{}", new_id().simple())));
        }
        sqlx::query(
            "INSERT INTO routine_triggers (id, company_id, routine_id, kind, public_id, \
             own_secret_ciphertext, created_by_agent_id, created_by_user_id, created_at, \
             updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(restore.company_id.to_string())
        .bind(restore.routine_id.to_string())
        .bind(kind)
        .bind(made.as_ref().map(|(_, public)| public.clone()))
        .bind(secret.map(|secret| secret.0.clone()))
        .bind(agent.clone())
        .bind(person.clone())
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *conn)
        .await?;
    }
    let enabled = trigger["enabled"].as_bool().unwrap_or(false);
    let cron = text("cronExpression").filter(|_| schedule);
    let zone = text("timezone").unwrap_or_else(|| "UTC".to_owned());
    let next_run = cron
        .as_deref()
        .filter(|_| enabled)
        .and_then(|cron| (restore.next_run)(cron, &zone, now()));
    // One saved in a zone nobody knows would only seem to be on.
    let enabled = enabled && (!schedule || next_run.is_some());
    sqlx::query(
        "UPDATE routine_triggers SET label = ?, enabled = ?, archived = 0, cron_expression = ?, \
         timezone = ?, next_run_at = ?, signing_mode = ?, replay_window_sec = ?, \
         setup_pending = ?, updated_by_agent_id = ?, updated_by_user_id = ?, updated_at = ? WHERE id = ?",
    )
    .bind(text("label"))
    .bind(i64::from(enabled))
    .bind(cron)
    .bind(text("timezone").filter(|_| schedule))
    .bind(next_run.map(fmt_time))
    .bind(text("signingMode").filter(|_| webhook))
    .bind(trigger["replayWindowSec"].as_i64().filter(|_| webhook))
    .bind(i64::from(webhook && trigger["setupPending"] == true))
    .bind(agent)
    .bind(person)
    .bind(&stamp)
    .bind(id.to_string())
    .execute(&mut *conn)
    .await?;
    Ok(made)
}

async fn revision_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    routine_id: Uuid,
    revision_id: Uuid,
) -> StoreResult<Option<Value>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM routine_revisions \
         WHERE id = ? AND routine_id = ? AND company_id = ?"
    )))
    .bind(revision_id.to_string())
    .bind(routine_id.to_string())
    .bind(company_id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    row.as_ref().map(revision_from).transpose()
}

pub(crate) async fn latest_on(
    conn: &mut AnyConnection,
    routine_id: Uuid,
) -> StoreResult<Option<Value>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM routine_revisions WHERE routine_id = ? \
         AND company_id = (SELECT company_id FROM routines WHERE id = ?) \
         ORDER BY revision_number DESC LIMIT 1"
    )))
    .bind(routine_id.to_string())
    .bind(routine_id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    row.as_ref().map(revision_from).transpose()
}

/// Save the routine as it is now. The caller has just changed it in the
/// same transaction. Two writers cannot take the same number: it is
/// unique, and the second one fails.
pub(crate) async fn append_on(
    conn: &mut AnyConnection,
    routine_id: Uuid,
    by: &IssueCreator,
    summary: &str,
) -> StoreResult<Value> {
    let snapshot = snapshot_on(conn, routine_id).await?;
    let latest = latest_on(conn, routine_id).await?;
    let number = latest.map_or(0, |row| row["revisionNumber"].as_i64().unwrap_or(0)) + 1;
    let routine = &snapshot["routine"];
    let stamp = fmt_time(now());
    let id = new_id();
    let person = by.user_id.clone().filter(|id| identity_stampable(id));
    sqlx::query(
        "INSERT INTO routine_revisions (id, company_id, routine_id, revision_number, title, \
         description, snapshot, change_summary, created_by_agent_id, created_by_user_id, \
         created_by_run_id, responsible_user_id, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(routine["companyId"].as_str().map(str::to_owned))
    .bind(routine_id.to_string())
    .bind(number)
    .bind(routine["title"].as_str().unwrap_or_default().to_owned())
    .bind(
        routine["description"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
    )
    .bind(snapshot.to_string())
    .bind(summary.to_owned())
    .bind(by.agent_id.map(|id| id.to_string()))
    .bind(person)
    .bind(by.run_id.map(|id| id.to_string()))
    .bind(routine["responsibleUserId"].as_str().map(str::to_owned))
    .bind(&stamp)
    .execute(&mut *conn)
    .await
    .map_err(|err| match err {
        sqlx::Error::Database(ref db) if db.is_unique_violation() => {
            StoreError::Conflict("Routine was updated by someone else".to_owned())
        }
        other => StoreError::Database(other),
    })?;
    sqlx::query("UPDATE routines SET latest_revision_number = ?, updated_at = ? WHERE id = ?")
        .bind(number)
        .bind(&stamp)
        .bind(routine_id.to_string())
        .execute(&mut *conn)
        .await?;
    latest_on(conn, routine_id)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("routine revision {id}")))
}

/// Add a trigger to a routine. Returns it and the revision.
pub(crate) async fn add_trigger_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    routine_id: Uuid,
    new: &NewRoutineTrigger<'_>,
    by: &IssueCreator,
) -> StoreResult<(RoutineTrigger, Value)> {
    let id = insert_trigger_on(conn, company_id, routine_id, new, by).await?;
    let summary = format!("Created {} trigger", new.kind);
    let revision = append_on(conn, routine_id, by, &summary).await?;
    let trigger = trigger_on(conn, id)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("routine trigger {id}")))?;
    Ok((trigger, revision))
}

/// The same without a revision, which the caller saves after the last one, as
/// each holds all of the routine.
pub(crate) async fn insert_trigger_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    routine_id: Uuid,
    new: &NewRoutineTrigger<'_>,
    by: &IssueCreator,
) -> StoreResult<Uuid> {
    let id = new_id();
    let stamp = fmt_time(now());
    let person = by.user_id.clone().filter(|id| identity_stampable(id));
    let agent = by.agent_id.map(|id| id.to_string());
    let (company_secret, own_secret) = match &new.secret {
        TriggerSecret::None => (None, None),
        TriggerSecret::Company(id) => (Some(id.to_string()), None),
        TriggerSecret::Own(secret) => (None, Some(secret.0.clone())),
    };
    if let Some(secret) = &company_secret {
        // It may have gone since the caller looked.
        let there: Option<String> = sqlx::query_scalar(
            "SELECT id FROM company_secrets WHERE id = ? AND company_id = ? \
             AND scope = 'company' AND status = 'active' AND deleted_at IS NULL",
        )
        .bind(secret.clone())
        .bind(company_id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        if there.is_none() {
            return Err(StoreError::NotFound(format!("secret {secret}")));
        }
    }
    sqlx::query(
        "INSERT INTO routine_triggers (id, company_id, routine_id, kind, label, enabled, \
         cron_expression, timezone, next_run_at, public_id, secret_id, \
         own_secret_ciphertext, replay_window_sec, signing_mode, setup_pending, created_by_agent_id, created_by_user_id, updated_by_agent_id, updated_by_user_id, \
         created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(routine_id.to_string())
    .bind(new.kind.to_owned())
    .bind(new.label.map(str::to_owned))
    .bind(i64::from(!new.disabled))
    .bind(new.cron_expression.map(str::to_owned))
    .bind(new.timezone.map(str::to_owned))
    .bind(new.next_run_at.map(fmt_time))
    .bind(new.public_id.map(str::to_owned))
    .bind(company_secret)
    .bind(own_secret)
    .bind(new.replay_window_sec)
    .bind(new.signing_mode.map(str::to_owned))
    .bind(i64::from(new.setup_pending))
    .bind(agent.clone())
    .bind(person.clone())
    .bind(agent)
    .bind(person)
    .bind(&stamp)
    .bind(&stamp)
    .execute(&mut *conn)
    .await
    .map_err(|err| match err {
        sqlx::Error::Database(ref db) if db.is_unique_violation() => {
            StoreError::Conflict("public_id already exists".to_owned())
        }
        other => StoreError::Database(other),
    })?;
    Ok(id)
}

impl Store {
    /// The newest revisions of a routine, newest first.
    pub async fn list_routine_revisions(
        &self,
        company_id: Uuid,
        routine_id: Uuid,
    ) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM routine_revisions WHERE company_id = ? AND routine_id = ? \
             ORDER BY revision_number DESC LIMIT ?"
        )))
        .bind(company_id.to_string())
        .bind(routine_id.to_string())
        .bind(MAX_REVISIONS)
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(revision_from).collect()
    }

    /// Turn a trigger off, which the scheduler does when its schedule can
    /// never fire. Returns the revision unless it was off already.
    pub async fn turn_off_routine_trigger(
        &self,
        trigger_id: Uuid,
        by: &IssueCreator,
    ) -> StoreResult<Option<Value>> {
        let mut tx = self.begin_write().await?;
        let routine: Option<String> = sqlx::query_scalar(
            "UPDATE routine_triggers SET enabled = 0, updated_at = ? \
             WHERE id = ? AND enabled = 1 RETURNING routine_id",
        )
        .bind(fmt_time(now()))
        .bind(trigger_id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(routine) = routine else {
            return Ok(None);
        };
        let routine = parse_uuid("routine_id", &routine)?;
        let summary = "Turned off a trigger whose schedule can never fire";
        let revision = append_on(&mut tx, routine, by, summary).await?;
        tx.commit().await?;
        Ok(Some(revision))
    }

    /// Add a trigger to a routine. Returns it and the revision.
    pub async fn add_routine_trigger(
        &self,
        company_id: Uuid,
        routine_id: Uuid,
        new: &NewRoutineTrigger<'_>,
        by: &IssueCreator,
    ) -> StoreResult<(RoutineTrigger, Value)> {
        let mut tx = self.begin_write().await?;
        let added = add_trigger_on(&mut tx, company_id, routine_id, new, by).await?;
        tx.commit().await?;
        Ok(added)
    }

    pub async fn get_routine_trigger(&self, id: Uuid) -> StoreResult<Option<RoutineTrigger>> {
        let mut conn = self.pool().acquire().await?;
        trigger_on(&mut conn, id).await
    }

    /// Change a trigger. Returns it with the revision, or nothing when it
    /// is gone.
    pub async fn update_routine_trigger(
        &self,
        id: Uuid,
        change: &RoutineTriggerUpdate,
        by: &IssueCreator,
    ) -> StoreResult<Option<(RoutineTrigger, Value)>> {
        let mut tx = self.begin_write().await?;
        let Some(before) = trigger_on(&mut tx, id).await? else {
            return Ok(None);
        };
        let testing = before.shown["setupPending"] == true;
        if change.setup_pending == Some(true) {
            check_testable_on(&mut tx, &before, change).await?;
        }
        let set = |column: &str| format!("{column} = CASE WHEN ? = 1 THEN ? ELSE {column} END");
        let sql = format!(
            "UPDATE routine_triggers SET {}, {}, {}, {}, {}, cron_expression = COALESCE(?, cron_expression), \
             timezone = COALESCE(?, timezone), next_run_at = COALESCE(?, next_run_at), \
             signing_mode = COALESCE(?, signing_mode), \
             replay_window_sec = COALESCE(?, replay_window_sec), \
             updated_by_agent_id = ?, updated_by_user_id = ?, updated_at = ? WHERE id = ?",
            set("label"),
            set("enabled"),
            set("archived"),
            set("setup_pending"),
            set("last_webhook_delivery"),
        );
        let flag = |given: bool| i64::from(given);
        let last = &before.shown["lastWebhookDelivery"];
        let ends = testing && change.setup_pending == Some(false);
        // The last real delivery shows again.
        let restored = (ends && last["test"] == true).then(|| {
            let previous = &last["previous"];
            (!previous.is_null()).then(|| previous.to_string())
        });
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(flag(change.label.is_some()))
            .bind(change.label.clone().flatten())
            .bind(flag(change.enabled.is_some()))
            .bind(change.enabled.map(i64::from))
            .bind(flag(change.archived.is_some()))
            .bind(change.archived.map(i64::from))
            .bind(flag(change.setup_pending.is_some()))
            .bind(change.setup_pending.map(i64::from))
            .bind(flag(restored.is_some()))
            .bind(restored.flatten())
            .bind(change.cron_expression.clone())
            .bind(change.timezone.clone())
            .bind(change.next_run_at.map(fmt_time))
            .bind(change.signing_mode.clone())
            .bind(change.replay_window_sec)
            .bind(by.agent_id.map(|id| id.to_string()))
            .bind(by.user_id.clone().filter(|id| identity_stampable(id)))
            .bind(fmt_time(now()))
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
        let Some(trigger) = trigger_on(&mut tx, id).await? else {
            return Ok(None);
        };
        let summary = match change.setup_pending {
            Some(true) if !testing => "Started testing webhook".to_owned(),
            Some(false) if testing => "Finished testing webhook".to_owned(),
            _ => format!("Updated {} trigger", trigger.kind),
        };
        let revision = append_on(&mut tx, trigger.routine_id, by, &summary).await?;
        tx.commit().await?;
        Ok(Some((trigger, revision)))
    }

    /// Delete a trigger. Returns the revision, or nothing when the trigger is gone.
    pub async fn delete_routine_trigger(
        &self,
        id: Uuid,
        by: &IssueCreator,
    ) -> StoreResult<Option<Value>> {
        let mut tx = self.begin_write().await?;
        let Some(trigger) = trigger_on(&mut tx, id).await? else {
            return Ok(None);
        };
        sqlx::query("DELETE FROM routine_triggers WHERE id = ?")
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
        let summary = format!("Deleted {} trigger", trigger.kind);
        let revision = append_on(&mut tx, trigger.routine_id, by, &summary).await?;
        tx.commit().await?;
        Ok(Some(revision))
    }

    /// Give a webhook trigger a new secret. A company secret it named is
    /// left as it is, and the trigger gets one of its own.
    pub async fn rotate_routine_trigger_secret(
        &self,
        id: Uuid,
        secret: &SealedSecret,
        by: &IssueCreator,
    ) -> StoreResult<Option<(RoutineTrigger, Value)>> {
        let mut tx = self.begin_write().await?;
        let Some(trigger) = trigger_on(&mut tx, id).await? else {
            return Ok(None);
        };
        let person = by.user_id.clone().filter(|id| identity_stampable(id));
        let agent = by.agent_id.map(|id| id.to_string());
        let stamp = fmt_time(now());
        sqlx::query(
            "UPDATE routine_triggers SET secret_id = NULL, own_secret_ciphertext = ?, last_rotated_at = ?, \
             last_webhook_delivery = NULL, updated_by_agent_id = ?, updated_by_user_id = ?, \
             updated_at = ? WHERE id = ?",
        )
        .bind(secret.0.clone())
        .bind(&stamp)
        .bind(agent)
        .bind(person)
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        let summary = "Rotated webhook trigger secret";
        let revision = append_on(&mut tx, trigger.routine_id, by, summary).await?;
        let Some(trigger) = trigger_on(&mut tx, id).await? else {
            return Ok(None);
        };
        tx.commit().await?;
        Ok(Some((trigger, revision)))
    }

    pub async fn get_routine_revision(
        &self,
        company_id: Uuid,
        routine_id: Uuid,
        revision_id: Uuid,
    ) -> StoreResult<Option<Value>> {
        let mut conn = self.pool().acquire().await?;
        revision_on(&mut conn, company_id, routine_id, revision_id).await
    }

    /// Put a routine and its triggers back as they were in a revision
    /// (TS `restoreRevision`), which makes a new one. The person it works
    /// for stays. The caller has checked who it goes to, how its webhooks are
    /// signed, and who may bring its environment variables back.
    pub async fn restore_routine_revision(
        &self,
        restore: &RoutineRestore<'_>,
        by: &IssueCreator,
    ) -> StoreResult<RestoredRoutine> {
        let (company, routine_id) = (restore.company_id, restore.routine_id);
        let mut tx = self.begin_write().await?;
        let revision = revision_on(&mut tx, company, routine_id, restore.revision_id)
            .await?
            .ok_or_else(|| StoreError::NotFound("Routine revision not found".to_owned()))?;
        let latest = latest_on(&mut tx, routine_id).await?;
        if latest.is_some_and(|latest| latest["id"] == revision["id"]) {
            return Err(StoreError::Conflict(
                "Selected revision is already the latest revision".to_owned(),
            ));
        }
        let previous: Option<String> =
            sqlx::query_scalar("SELECT description FROM routines WHERE id = ?")
                .bind(routine_id.to_string())
                .fetch_one(&mut *tx)
                .await?;
        let mut routine = revision["snapshot"]["routine"].clone();
        // Where it is now stays when the caller cannot see it: they were
        // shown nothing there, and its work must not come out unnoticed.
        let now_in = snapshot_on(&mut tx, routine_id).await?["routine"].take();
        let mut places = routine.clone();
        for field in ["projectId", "parentIssueId"] {
            let place = &now_in[field];
            if !place.is_null() && !sees_on(&mut tx, company, restore.scope, field, place).await? {
                routine[field] = place.clone();
                places[field] = Value::Null;
            }
        }
        check_places_on(&mut tx, company, restore.scope, &places).await?;
        // Whom it works for is not brought back.
        routine["responsibleUserId"] = now_in["responsibleUserId"].clone();
        if now_in["env"] != *restore.env_from {
            return Err(StoreError::Conflict(
                "Routine was updated by someone else".to_owned(),
            ));
        }
        routine_env::check_own_secrets(&now_in, &routine, by)?;
        if routine["env"] != now_in["env"] {
            routine_env::bind_on(&mut tx, company, routine_id, &routine["env"]).await?;
        }
        let text = |field: &str| routine[field].as_str().map(str::to_owned);
        sqlx::query(
            "UPDATE routines SET project_id = ?, goal_id = ?, parent_issue_id = ?, title = ?, \
             description = ?, assignee_agent_id = ?, priority = ?, status = ?, \
             concurrency_policy = ?, catch_up_policy = ?, activity_gate_policy = ?, \
             activity_gate_scope = ?, variables = ?, env = ?, updated_by_agent_id = ?, \
             updated_by_user_id = ?, updated_at = ? WHERE id = ? AND company_id = ?",
        )
        .bind(text("projectId"))
        .bind(text("goalId"))
        .bind(text("parentIssueId"))
        .bind(text("title"))
        .bind(text("description"))
        .bind(text("assigneeAgentId"))
        .bind(text("priority"))
        .bind(text("status"))
        .bind(text("concurrencyPolicy"))
        .bind(text("catchUpPolicy"))
        .bind(text("activityGatePolicy"))
        .bind(text("activityGateScope"))
        .bind(routine["variables"].to_string())
        .bind(
            Some(&routine["env"])
                .filter(|env| !env.is_null())
                .map(Value::to_string),
        )
        .bind(by.agent_id.map(|id| id.to_string()))
        .bind(by.user_id.clone().filter(|id| identity_stampable(id)))
        .bind(fmt_time(now()))
        .bind(routine_id.to_string())
        .bind(company.to_string())
        .execute(&mut *tx)
        .await?;

        let empty = Vec::new();
        let triggers = revision["snapshot"]["triggers"]
            .as_array()
            .unwrap_or(&empty);
        let current: Vec<String> =
            sqlx::query_scalar("SELECT id FROM routine_triggers WHERE routine_id = ?")
                .bind(routine_id.to_string())
                .fetch_all(&mut *tx)
                .await?;
        for id in current {
            if !triggers.iter().any(|trigger| trigger["id"] == id.as_str()) {
                sqlx::query("DELETE FROM routine_triggers WHERE id = ?")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        let mut new_webhooks = Vec::new();
        for trigger in triggers {
            new_webhooks.extend(restore_trigger_on(&mut tx, restore, trigger, by).await?);
        }
        let restored_number = revision["revisionNumber"].as_i64().unwrap_or_default();
        let summary = format!("Restored from revision {restored_number}");
        let mut made = append_on(&mut tx, routine_id, by, &summary).await?;
        sqlx::query("UPDATE routine_revisions SET restored_from_revision_id = ? WHERE id = ?")
            .bind(restore.revision_id.to_string())
            .bind(made["id"].as_str().unwrap_or_default().to_owned())
            .execute(&mut *tx)
            .await?;
        made["restoredFromRevisionId"] = json!(restore.revision_id);
        tx.commit().await?;
        Ok(RestoredRoutine {
            revision: made,
            restored_number,
            previous_description: previous.unwrap_or_default(),
            new_webhooks,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paperclip_domain::IssuePriority;

    #[test]
    fn a_firing_leaves_a_schedule_changed_meanwhile() {
        sqlx::test_block_on(async {
            let store = Store::connect_memory().await.unwrap();
            let company = store.create_company("Acme", "SCH").await.unwrap().id;
            let routine = store
                .create_routine(company, "Daily", None, None, None, IssuePriority::Low)
                .await
                .unwrap();
            let routine = parse_uuid("id", routine["id"].as_str().unwrap()).unwrap();
            let due = now();
            let later = due + time::Duration::days(7);
            let id = store
                .create_routine_trigger(company, routine, "schedule", None, None, Some(due), None)
                .await
                .unwrap();
            let next = async || -> Option<String> {
                sqlx::query_scalar("SELECT next_run_at FROM routine_triggers WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_one(store.pool())
                    .await
                    .unwrap()
            };
            let by = IssueCreator::default();
            let change = RoutineTriggerUpdate {
                next_run_at: Some(later),
                ..Default::default()
            };
            store
                .update_routine_trigger(id, &change, &by)
                .await
                .unwrap();
            store.set_trigger_result(id, "ok").await.unwrap();
            assert_eq!(next().await, Some(fmt_time(later)));
            // Turned off after it was found due: it is not claimed.
            store.turn_off_routine_trigger(id, &by).await.unwrap();
            let claimed = store
                .mark_trigger_fired_cas(id, &fmt_time(later), None, "firing")
                .await
                .unwrap();
            assert!(!claimed);
        });
    }
}
