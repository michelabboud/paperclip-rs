//! The history of a routine (P10, plan
//! `docs/plans/parity/p10-routine-history.md`). Every change to a routine
//! or its triggers saves the whole of it as a revision, in the same
//! transaction. Mirrors TS `routine-revision-writes.ts` and
//! `routines.ts:572-639`, `:981-1012`.

use serde_json::{Value, json};
use sqlx::any::AnyRow;
use sqlx::{AnyConnection, Row};
use uuid::Uuid;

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
    pub cron_expression: Option<&'a str>,
    pub timezone: Option<&'a str>,
    pub next_run_at: Option<time::OffsetDateTime>,
    pub public_id: Option<&'a str>,
    pub secret_id: Option<Uuid>,
    pub replay_window_sec: Option<i64>,
    pub signing_mode: Option<&'a str>,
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
        sqlx::query(
            "INSERT INTO routine_triggers (id, company_id, routine_id, kind, cron_expression, \
             timezone, next_run_at, public_id, secret_id, replay_window_sec, signing_mode, \
             created_by_agent_id, created_by_user_id, updated_by_agent_id, updated_by_user_id, \
             created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(routine_id.to_string())
        .bind(new.kind.to_owned())
        .bind(new.cron_expression.map(str::to_owned))
        .bind(new.timezone.map(str::to_owned))
        .bind(new.next_run_at.map(fmt_time))
        .bind(new.public_id.map(str::to_owned))
        .bind(new.secret_id.map(|id| id.to_string()))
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
}
