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
use super::{
    IssueCreator, NewSecret, Store, StoreError, StoreResult, fmt_time, identity_stampable, new_id,
    now, parse_uuid,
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
    /// One made for this trigger.
    Own(NewTriggerSecret),
}

/// An encrypted secret for one trigger. The caller made the value and
/// shows it once.
#[derive(Clone)]
pub struct NewTriggerSecret {
    pub ciphertext: String,
    pub value_sha256: String,
    pub fingerprint_sha256: String,
}

impl std::fmt::Debug for NewTriggerSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NewTriggerSecret(..)")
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
    /// One new secret for each webhook of the revision, by trigger ID.
    /// Only a webhook that was deleted since takes its one.
    pub secrets: &'a HashMap<Uuid, NewTriggerSecret>,
    pub next_run: fn(&str, time::OffsetDateTime) -> Option<time::OffsetDateTime>,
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
async fn snapshot_on(conn: &mut AnyConnection, routine_id: Uuid) -> StoreResult<Value> {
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
         replay_window_sec, last_rotated_at, created_at, updated_at \
         FROM routine_triggers WHERE id = ?",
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
            "createdAt": text("created_at")?,
            "updatedAt": text("updated_at")?,
        }),
    }))
}

/// The secret made for this trigger, if nothing else has come to use it.
async fn own_secret_on(conn: &mut AnyConnection, trigger: Uuid) -> StoreResult<Option<Uuid>> {
    let id: Option<String> = sqlx::query_scalar(
        "SELECT t.secret_id FROM routine_triggers t JOIN company_secrets s \
           ON s.id = t.secret_id AND s.company_id = t.company_id AND s.deleted_at IS NULL \
         WHERE t.id = ? AND t.owns_secret = 1 \
           AND NOT EXISTS (SELECT 1 FROM routine_triggers o \
             WHERE o.secret_id = t.secret_id AND o.id <> t.id) \
           AND NOT EXISTS (SELECT 1 FROM company_secret_bindings b \
             WHERE b.secret_id = t.secret_id) \
           AND NOT EXISTS (SELECT 1 FROM chat_endpoints c \
             WHERE c.company_id = t.company_id \
               AND (c.signing_secret_id = t.secret_id OR c.webhook_secret_id = t.secret_id))",
    )
    .bind(trigger.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    id.map(|id| parse_uuid("secret_id", &id)).transpose()
}

/// Store a new secret for a trigger (TS `createWebhookSecret`).
async fn insert_own_secret_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    routine_id: Uuid,
    secret: &NewTriggerSecret,
    by: &IssueCreator,
) -> StoreResult<Uuid> {
    let new = NewSecret {
        company_id,
        name: format!("routine-{routine_id}-{}", new_id().simple()),
        key: None,
        scope: "company".to_owned(),
        ciphertext: secret.ciphertext.clone(),
        created_by_user_id: by.user_id.clone().filter(|id| identity_stampable(id)),
        provider: None,
        description: Some(format!("Webhook auth for routine {routine_id}")),
        external_ref: None,
        provider_config_id: None,
        owner_user_id: None,
        user_secret_definition_id: None,
        owner_agent_id: None,
        owner_project_id: None,
        owner_plugin_id: None,
        value_sha256: secret.value_sha256.clone(),
        fingerprint_sha256: secret.fingerprint_sha256.clone(),
    };
    Store::insert_secret_on(conn, &new).await
}

/// Remove a trigger, and its secret if that was made for it.
async fn delete_trigger_on(conn: &mut AnyConnection, id: Uuid) -> StoreResult<()> {
    let secret = own_secret_on(conn, id).await?;
    sqlx::query("DELETE FROM routine_triggers WHERE id = ?")
        .bind(id.to_string())
        .execute(&mut *conn)
        .await?;
    if let Some(secret) = secret {
        sqlx::query("DELETE FROM company_secrets WHERE id = ?")
            .bind(secret.to_string())
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Refuse a restore into work its caller cannot open, or that is gone.
/// Both answer the same.
async fn check_places_on(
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
        let mut secret_id = None;
        if webhook {
            let secret = restore.secrets.get(&id).ok_or_else(|| {
                StoreError::InvalidData("trigger".to_owned(), "no new secret given".to_owned())
            })?;
            let (company, routine) = (restore.company_id, restore.routine_id);
            secret_id = Some(insert_own_secret_on(conn, company, routine, secret, by).await?);
            made = Some((id, format!("rt_{}", new_id().simple())));
        }
        sqlx::query(
            "INSERT INTO routine_triggers (id, company_id, routine_id, kind, public_id, \
             secret_id, owns_secret, created_by_agent_id, created_by_user_id, created_at, \
             updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(restore.company_id.to_string())
        .bind(restore.routine_id.to_string())
        .bind(kind)
        .bind(made.as_ref().map(|(_, public)| public.clone()))
        .bind(secret_id.map(|id| id.to_string()))
        .bind(i64::from(secret_id.is_some()))
        .bind(agent.clone())
        .bind(person.clone())
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *conn)
        .await?;
    }
    let enabled = trigger["enabled"].as_bool().unwrap_or(false);
    let cron = text("cronExpression").filter(|_| schedule);
    let next_run = cron
        .as_deref()
        .filter(|_| enabled)
        .and_then(|cron| (restore.next_run)(cron, now()));
    sqlx::query(
        "UPDATE routine_triggers SET label = ?, enabled = ?, archived = 0, cron_expression = ?, \
         timezone = ?, next_run_at = ?, signing_mode = ?, replay_window_sec = ?, \
         updated_by_agent_id = ?, updated_by_user_id = ?, updated_at = ? WHERE id = ?",
    )
    .bind(text("label"))
    .bind(i64::from(enabled))
    .bind(cron)
    .bind(text("timezone").filter(|_| schedule))
    .bind(next_run.map(fmt_time))
    .bind(text("signingMode").filter(|_| webhook))
    .bind(trigger["replayWindowSec"].as_i64().filter(|_| webhook))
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

async fn latest_on(conn: &mut AnyConnection, routine_id: Uuid) -> StoreResult<Option<Value>> {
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

    /// Change a routine's status. Returns the routine, and the revision
    /// unless nothing changed.
    pub async fn set_routine_status(
        &self,
        id: Uuid,
        status: &str,
        by: &IssueCreator,
    ) -> StoreResult<(Value, Option<Value>)> {
        let mut tx = self.begin_write().await?;
        let changed = sqlx::query(
            "UPDATE routines SET status = ?, updated_at = ? WHERE id = ? AND status <> ?",
        )
        .bind(status.to_owned())
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .bind(status.to_owned())
        .execute(&mut *tx)
        .await?;
        let revision = if changed.rows_affected() > 0 {
            Some(append_on(&mut tx, id, by, "Updated routine").await?)
        } else {
            None
        };
        tx.commit().await?;
        Ok((self.get_routine(id).await?, revision))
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

    /// Add a trigger to a routine. Returns its ID and the revision.
    pub async fn add_routine_trigger(
        &self,
        company_id: Uuid,
        routine_id: Uuid,
        new: &NewRoutineTrigger<'_>,
        by: &IssueCreator,
    ) -> StoreResult<(Uuid, Value)> {
        let id = new_id();
        let stamp = fmt_time(now());
        let person = by.user_id.clone().filter(|id| identity_stampable(id));
        let agent = by.agent_id.map(|id| id.to_string());
        let mut tx = self.begin_write().await?;
        let (secret, own) = match &new.secret {
            TriggerSecret::None => (None, false),
            TriggerSecret::Company(id) => (Some(*id), false),
            TriggerSecret::Own(secret) => {
                let id = insert_own_secret_on(&mut tx, company_id, routine_id, secret, by).await?;
                (Some(id), true)
            }
        };
        sqlx::query(
            "INSERT INTO routine_triggers (id, company_id, routine_id, kind, cron_expression, \
             timezone, next_run_at, public_id, secret_id, owns_secret, replay_window_sec, \
             signing_mode, created_by_agent_id, created_by_user_id, updated_by_agent_id, updated_by_user_id, \
             created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(routine_id.to_string())
        .bind(new.kind.to_owned())
        .bind(new.cron_expression.map(str::to_owned))
        .bind(new.timezone.map(str::to_owned))
        .bind(new.next_run_at.map(fmt_time))
        .bind(new.public_id.map(str::to_owned))
        .bind(secret.map(|id| id.to_string()))
        .bind(i64::from(own))
        .bind(new.replay_window_sec)
        .bind(new.signing_mode.map(str::to_owned))
        .bind(agent.clone())
        .bind(person.clone())
        .bind(agent)
        .bind(person)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await
        .map_err(|err| match err {
            sqlx::Error::Database(ref db) if db.is_unique_violation() => {
                StoreError::Conflict("public_id already exists".to_owned())
            }
            other => StoreError::Database(other),
        })?;
        let summary = format!("Created {} trigger", new.kind);
        let revision = append_on(&mut tx, routine_id, by, &summary).await?;
        tx.commit().await?;
        Ok((id, revision))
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
        let set = |column: &str| format!("{column} = CASE WHEN ? = 1 THEN ? ELSE {column} END");
        let sql = format!(
            "UPDATE routine_triggers SET {}, {}, {}, cron_expression = COALESCE(?, cron_expression), \
             timezone = COALESCE(?, timezone), next_run_at = COALESCE(?, next_run_at), \
             signing_mode = COALESCE(?, signing_mode), \
             replay_window_sec = COALESCE(?, replay_window_sec), \
             updated_by_agent_id = ?, updated_by_user_id = ?, updated_at = ? WHERE id = ?",
            set("label"),
            set("enabled"),
            set("archived"),
        );
        let flag = |given: bool| i64::from(given);
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(flag(change.label.is_some()))
            .bind(change.label.clone().flatten())
            .bind(flag(change.enabled.is_some()))
            .bind(change.enabled.map(i64::from))
            .bind(flag(change.archived.is_some()))
            .bind(change.archived.map(i64::from))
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
        let summary = format!("Updated {} trigger", trigger.kind);
        let revision = append_on(&mut tx, trigger.routine_id, by, &summary).await?;
        tx.commit().await?;
        Ok(Some((trigger, revision)))
    }

    /// Delete a trigger, and its secret if that was made for it. Returns
    /// the revision, or nothing when the trigger is gone.
    pub async fn delete_routine_trigger(
        &self,
        id: Uuid,
        by: &IssueCreator,
    ) -> StoreResult<Option<Value>> {
        let mut tx = self.begin_write().await?;
        let Some(trigger) = trigger_on(&mut tx, id).await? else {
            return Ok(None);
        };
        delete_trigger_on(&mut tx, id).await?;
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
        secret: &NewTriggerSecret,
        by: &IssueCreator,
    ) -> StoreResult<Option<(RoutineTrigger, Value)>> {
        let mut tx = self.begin_write().await?;
        let Some(trigger) = trigger_on(&mut tx, id).await? else {
            return Ok(None);
        };
        let person = by.user_id.clone().filter(|id| identity_stampable(id));
        let agent = by.agent_id.map(|id| id.to_string());
        let secret_id = match own_secret_on(&mut tx, id).await? {
            Some(own) => {
                Store::rotate_secret_on(
                    &mut tx,
                    own,
                    &secret.ciphertext,
                    &secret.value_sha256,
                    &secret.fingerprint_sha256,
                    person.as_deref(),
                    agent.as_deref(),
                )
                .await?;
                own
            }
            None => {
                let (company, routine) = (trigger.company_id, trigger.routine_id);
                insert_own_secret_on(&mut tx, company, routine, secret, by).await?
            }
        };
        let stamp = fmt_time(now());
        sqlx::query(
            "UPDATE routine_triggers SET secret_id = ?, owns_secret = 1, last_rotated_at = ?, \
             last_webhook_delivery = NULL, updated_by_agent_id = ?, updated_by_user_id = ?, \
             updated_at = ? WHERE id = ?",
        )
        .bind(secret_id.to_string())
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
    /// for stays, and so do its environment variables: nothing here edits
    /// or reads those yet. The caller has checked who it goes to and how
    /// its webhooks are signed.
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
        let routine = &revision["snapshot"]["routine"];
        check_places_on(&mut tx, company, restore.scope, routine).await?;
        let text = |field: &str| routine[field].as_str().map(str::to_owned);
        sqlx::query(
            "UPDATE routines SET project_id = ?, goal_id = ?, parent_issue_id = ?, title = ?, \
             description = ?, assignee_agent_id = ?, priority = ?, status = ?, \
             concurrency_policy = ?, catch_up_policy = ?, activity_gate_policy = ?, \
             activity_gate_scope = ?, variables = ?, updated_by_agent_id = ?, \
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
                delete_trigger_on(&mut tx, parse_uuid("id", &id)?).await?;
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
