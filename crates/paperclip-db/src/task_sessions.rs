//! The sessions agents go on with from run to run, one for each task, and
//! how it stands with an agent at work (P17; TS `agent_task_sessions`,
//! `agent_runtime_state`, `services/heartbeat/run-state.ts`).

use std::collections::BTreeSet;

use paperclip_domain::{HeartbeatRun, new_id, now};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::automation::ask;
use super::resource_visibility::{ReadScope, issue_read_condition};
use super::{Store, StoreResult, fmt_time, int, opt_text, text};

/// What an agent goes on with at its next run on a task.
#[derive(Debug, Clone)]
pub struct TaskSession {
    pub id: String,
    pub session: String,
    pub digest: String,
    pub last_error: Option<String>,
}

/// The session a run had.
#[derive(Debug, Clone, Copy)]
pub struct EndedSession<'a> {
    pub task: Uuid,
    pub adapter: &'a str,
    pub session: &'a str,
    pub cwd: &'a str,
    pub digest: &'a str,
    /// The one it went on with, if it did.
    pub resumed: Option<&'a str>,
    pub error: Option<&'a str>,
}

/// How much a session was used.
#[derive(Debug, Clone)]
pub struct SessionUse {
    pub runs: i64,
    pub first_at: String,
    pub last_at: String,
    pub last_usage: Option<Value>,
}

fn shown_session(row: &AnyRow) -> StoreResult<Value> {
    let session = text(row, "session_id")?;
    Ok(json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "agentId": text(row, "agent_id")?,
        "adapterType": text(row, "adapter_type")?,
        "taskKey": text(row, "issue_id")?,
        "sessionParamsJson": { "sessionId": session, "cwd": text(row, "cwd")? },
        "sessionDisplayId": session,
        "lastRunId": opt_text(row, "last_run_id")?,
        "lastError": opt_text(row, "last_error")?,
        "goalCapabilityJson": null,
        "goalJson": null,
        "goalStatus": null,
        "goalDesiredState": null,
        "goalSourceId": null,
        "goalSourceCursor": null,
        "goalRevision": 0,
        "goalObservedAt": null,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

/// Forget these sessions of an agent, and all that go on from the same first
/// one: whatever their ids, they remember what was in it. In one transaction,
/// or a run could go on with one of them meanwhile. Whether there was any.
pub(super) async fn forget_sessions_on(
    conn: &mut AnyConnection,
    company: Uuid,
    agent: &str,
    mut sessions: Vec<String>,
    root: Option<&str>,
) -> StoreResult<bool> {
    let whose = [company.to_string(), agent.to_owned()];
    if let Some(root) = root {
        let sql = "SELECT session_id_before, session_id_after FROM heartbeat_runs \
                   WHERE company_id = ? AND agent_id = ? AND session_root = ?";
        let values = whose.iter().cloned().chain([root.to_owned()]);
        let rows = ask!(sql.to_owned(), values).fetch_all(&mut *conn).await?;
        let mut found = vec![root.to_owned()];
        for row in &rows {
            found.extend(opt_text(row, "session_id_before")?);
            found.extend(opt_text(row, "session_id_after")?);
        }
        for session in found {
            if !sessions.contains(&session) {
                sessions.push(session);
            }
        }
    }
    if sessions.is_empty() {
        return Ok(false);
    }
    let marks = vec!["?"; sessions.len()].join(", ");
    let with = |times: usize| {
        let sessions = std::iter::repeat_n(&sessions, times).flatten();
        sessions.cloned().collect::<Vec<_>>()
    };
    let sql = format!(
        "DELETE FROM agent_task_sessions WHERE company_id = ? AND agent_id = ? \
         AND (session_id IN ({marks}) OR session_root IN ({marks}))"
    );
    let values = whose.iter().cloned().chain(with(2));
    let gone = ask!(sql, values).execute(&mut *conn).await?;
    let mut forgot = gone.rows_affected() > 0;

    let without = |column: &str| {
        format!("{column} = CASE WHEN {column} IN ({marks}) THEN NULL ELSE {column} END")
    };
    let sql = format!(
        "UPDATE heartbeat_runs SET {}, {}, {} WHERE company_id = ? AND agent_id = ? \
         AND (session_id_before IN ({marks}) OR session_id_after IN ({marks}) \
           OR session_root IN ({marks}))",
        without("session_id_before"),
        without("session_id_after"),
        without("session_root"),
    );
    let values = with(3).into_iter().chain(whose.clone()).chain(with(3));
    let gone = ask!(sql, values).execute(&mut *conn).await?;
    forgot |= gone.rows_affected() > 0;

    let sql = format!(
        "SELECT id, result_json FROM heartbeat_runs WHERE company_id = ? AND agent_id = ? \
         AND (json_extract(result_json, '$.sessionId') IN ({marks}) \
           OR json_extract(result_json, '$.session_id') IN ({marks}))"
    );
    let values = whose.iter().cloned().chain(with(2));
    let rows = ask!(sql, values).fetch_all(&mut *conn).await?;
    for row in rows {
        let result = opt_text(&row, "result_json")?.unwrap_or_default();
        let Ok(Value::Object(mut result)) = serde_json::from_str(&result) else {
            continue;
        };
        for key in ["sessionId", "session_id"] {
            let named = result.get(key).and_then(Value::as_str);
            if named.is_some_and(|named| sessions.iter().any(|session| session == named)) {
                result.remove(key);
            }
        }
        sqlx::query("UPDATE heartbeat_runs SET result_json = ? WHERE id = ?")
            .bind(Value::Object(result).to_string())
            .bind(text(&row, "id")?)
            .execute(&mut *conn)
            .await?;
        forgot = true;
    }
    Ok(forgot)
}

impl Store {
    pub async fn task_session(
        &self,
        agent: Uuid,
        task: Uuid,
        adapter: &str,
    ) -> StoreResult<Option<TaskSession>> {
        let row = sqlx::query(
            "SELECT id, session_id, settings_digest, last_error FROM agent_task_sessions \
             WHERE agent_id = ? AND issue_id = ? AND adapter_type = ?",
        )
        .bind(agent.to_string())
        .bind(task.to_string())
        .bind(adapter.to_owned())
        .fetch_optional(self.pool())
        .await?;
        row.map(|row| {
            Ok(TaskSession {
                id: text(&row, "id")?,
                session: text(&row, "session_id")?,
                digest: text(&row, "settings_digest")?,
                last_error: opt_text(&row, "last_error")?,
            })
        })
        .transpose()
    }

    /// The newest run of an agent on a task that goes on or is still to come.
    pub async fn run_ahead_on(&self, agent: Uuid, task: Uuid) -> StoreResult<Option<String>> {
        let run = sqlx::query_scalar(
            "SELECT id FROM heartbeat_runs WHERE agent_id = ? AND issue_id = ? \
               AND status IN ('queued', 'scheduled_retry', 'running') \
             ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(agent.to_string())
        .bind(task.to_string())
        .fetch_optional(self.pool())
        .await?;
        Ok(run)
    }

    /// Has a run go on with a session, unless that was forgotten meanwhile.
    pub async fn resume_session(&self, run: Uuid, from: &TaskSession) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        if !self.sqlite {
            // Whoever has it forgotten waits, or is waited for.
            sqlx::query("SELECT id FROM agent_task_sessions WHERE id = ? FOR SHARE")
                .bind(from.id.clone())
                .fetch_optional(&mut *tx)
                .await?;
        }
        let done = sqlx::query(
            "UPDATE heartbeat_runs SET session_id_before = ?, session_root = \
               (SELECT s.session_root FROM agent_task_sessions s WHERE s.id = ?) \
             WHERE id = ? AND status = 'running' AND EXISTS (SELECT 1 FROM agent_task_sessions s \
               WHERE s.id = ? AND s.session_id = ? AND s.agent_id = heartbeat_runs.agent_id)",
        )
        .bind(from.session.clone())
        .bind(from.id.clone())
        .bind(run.to_string())
        .bind(from.id.clone())
        .bind(from.session.clone())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected() == 1)
    }

    /// The run does not go on with a session after all.
    pub async fn leave_session(&self, run: Uuid) -> StoreResult<()> {
        sqlx::query(
            "UPDATE heartbeat_runs SET session_id_before = NULL, session_root = NULL WHERE id = ?",
        )
        .bind(run.to_string())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Keep the session of a run for the next one on its task. Not when it was
    /// to be forgotten while the run worked.
    pub async fn keep_session(
        &self,
        run: &HeartbeatRun,
        ended: &EndedSession<'_>,
    ) -> StoreResult<bool> {
        let stamp = fmt_time(now());
        let mut tx = self.begin_write().await?;
        // What was forgotten left no trace on the runs that had it.
        let noted = sqlx::query(
            "UPDATE heartbeat_runs SET session_id_after = ?, \
               session_root = COALESCE(session_root, ?) \
             WHERE id = ? AND status IN ('running', 'cancelled') \
               AND COALESCE(session_id_before, '') = ? \
               AND NOT EXISTS (SELECT 1 FROM agent_session_resets x \
                 WHERE x.agent_id = heartbeat_runs.agent_id \
                   AND x.reset_at > COALESCE(heartbeat_runs.started_at, ''))",
        )
        .bind(ended.session.to_owned())
        .bind(ended.session.to_owned())
        .bind(run.id.to_string())
        .bind(ended.resumed.unwrap_or_default().to_owned())
        .execute(&mut *tx)
        .await?;
        if noted.rows_affected() == 0 {
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO agent_task_sessions (id, company_id, agent_id, issue_id, adapter_type, \
               session_id, session_root, cwd, settings_digest, last_run_id, last_error, \
               created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, \
               (SELECT r.session_root FROM heartbeat_runs r WHERE r.id = ?), ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (agent_id, issue_id, adapter_type) DO UPDATE SET \
               session_id = excluded.session_id, session_root = excluded.session_root, \
               cwd = excluded.cwd, \
               settings_digest = excluded.settings_digest, last_run_id = excluded.last_run_id, \
               last_error = excluded.last_error, updated_at = excluded.updated_at",
        )
        .bind(new_id().to_string())
        .bind(run.company_id.to_string())
        .bind(run.agent_id.to_string())
        .bind(ended.task.to_string())
        .bind(ended.adapter.to_owned())
        .bind(ended.session.to_owned())
        .bind(run.id.to_string())
        .bind(ended.cwd.to_owned())
        .bind(ended.digest.to_owned())
        .bind(run.id.to_string())
        .bind(ended.error.map(str::to_owned))
        .bind(stamp.clone())
        .bind(stamp)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// The next run on a task begins a new session.
    pub async fn drop_session(&self, agent: Uuid, task: Uuid, adapter: &str) -> StoreResult<()> {
        sqlx::query(
            "DELETE FROM agent_task_sessions \
             WHERE agent_id = ? AND issue_id = ? AND adapter_type = ?",
        )
        .bind(agent.to_string())
        .bind(task.to_string())
        .bind(adapter.to_owned())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    pub async fn session_use(&self, agent: Uuid, session: &str) -> StoreResult<Option<SessionUse>> {
        let row = sqlx::query(
            "SELECT COUNT(*) AS runs, MIN(created_at) AS first_at, MAX(created_at) AS last_at, \
               (SELECT l.usage_json FROM heartbeat_runs l \
                 WHERE l.session_id_after = ? AND l.agent_id = ? \
                 ORDER BY l.created_at DESC, l.id DESC LIMIT 1) AS last_usage \
             FROM heartbeat_runs WHERE session_id_after = ? AND agent_id = ?",
        )
        .bind(session.to_owned())
        .bind(agent.to_string())
        .bind(session.to_owned())
        .bind(agent.to_string())
        .fetch_one(self.pool())
        .await?;
        let ends = (opt_text(&row, "first_at")?, opt_text(&row, "last_at")?);
        let (Some(first_at), Some(last_at)) = ends else {
            return Ok(None);
        };
        let last_usage = opt_text(&row, "last_usage")?;
        Ok(Some(SessionUse {
            runs: int(&row, "runs")?,
            first_at,
            last_at,
            last_usage: last_usage.and_then(|text| serde_json::from_str(&text).ok()),
        }))
    }

    /// The sessions of an agent on tasks that `scope` may read, the last used
    /// first.
    pub async fn task_sessions(
        &self,
        company: Uuid,
        agent: Uuid,
        scope: &ReadScope,
    ) -> StoreResult<Vec<Value>> {
        let readable = issue_read_condition("i", scope);
        let sql = format!(
            "SELECT s.* FROM agent_task_sessions s JOIN issues i ON i.id = s.issue_id \
             WHERE s.company_id = ? AND s.agent_id = ? AND {} \
             ORDER BY s.updated_at DESC, s.created_at DESC, s.id DESC",
            readable.sql
        );
        let values = [company.to_string(), agent.to_string()].into_iter();
        let values = values.chain(readable.binds);
        let rows = ask!(sql, values).fetch_all(self.pool()).await?;
        rows.iter().map(shown_session).collect()
    }

    /// Have an agent forget its sessions, all or those of a task by its id or
    /// number, if `scope` may read it. How many there were on tasks that it
    /// may read.
    pub async fn reset_sessions(
        &self,
        company: Uuid,
        agent: Uuid,
        task: Option<&str>,
        scope: &ReadScope,
        by: &str,
    ) -> StoreResult<i64> {
        let mut tx = self.begin_write().await?;
        sqlx::query(
            "INSERT INTO agent_session_resets (agent_id, company_id, reset_at) VALUES (?, ?, ?) \
             ON CONFLICT (agent_id) DO UPDATE SET reset_at = excluded.reset_at",
        )
        .bind(agent.to_string())
        .bind(company.to_string())
        .bind(fmt_time(now()))
        .execute(&mut *tx)
        .await?;
        let readable = issue_read_condition("i", scope);
        let sql = format!(
            "SELECT s.id FROM agent_task_sessions s JOIN issues i ON i.id = s.issue_id \
             WHERE s.company_id = ? AND s.agent_id = ? AND {}",
            readable.sql
        );
        let whose = vec![company.to_string(), agent.to_string()];
        let shown = ask!(sql, whose.clone().into_iter().chain(readable.binds));
        let shown = shown.fetch_all(&mut *tx).await?.len();
        let mut sql =
            "DELETE FROM agent_task_sessions WHERE company_id = ? AND agent_id = ?".to_owned();
        let mut values = whose;
        if let Some(task) = task {
            let readable = issue_read_condition("i", scope);
            sql.push_str(&format!(
                " AND issue_id IN (SELECT i.id FROM issues i WHERE i.company_id = ? \
                   AND (i.id = ? OR i.identifier = ?) AND {})",
                readable.sql
            ));
            values.extend([
                company.to_string(),
                task.to_lowercase(),
                task.to_uppercase(),
            ]);
            values.extend(readable.binds);
        }
        let gone = ask!(sql, values).execute(&mut *tx).await?;
        let details = json!({ "taskKey": task });
        let about = agent.to_string();
        let action = "agent.runtime_session_reset";
        self.log_activity_on(
            &mut tx, company, "user", by, action, "agent", &about, None, None, &details,
        )
        .await?;
        tx.commit().await?;
        // Of those on other tasks nothing is told.
        Ok((shown as i64).min(gone.rows_affected() as i64))
    }

    /// How it stands with an agent at work: its last run and session, and what
    /// it used. Of a run that `scope` may not read only the status is told.
    pub async fn runtime_state(
        &self,
        company: Uuid,
        agent: Uuid,
        scope: &ReadScope,
    ) -> StoreResult<Value> {
        let sessions = self.task_sessions(company, agent, scope).await?;
        let session = sessions.first();
        let company_id = company;
        let (company, agent) = (company.to_string(), agent.to_string());
        let row = sqlx::query(
            "SELECT a.adapter_type, a.created_at, x.reset_at FROM agents a \
             LEFT JOIN agent_session_resets x ON x.agent_id = a.id \
             WHERE a.id = ? AND a.company_id = ?",
        )
        .bind(agent.clone())
        .bind(company.clone())
        .fetch_one(self.pool())
        .await?;
        let created_at = text(&row, "created_at")?;
        let reset_at = opt_text(&row, "reset_at")?;
        let last = sqlx::query(
            "SELECT id, status, error, finished_at FROM heartbeat_runs \
             WHERE company_id = ? AND agent_id = ? AND finished_at IS NOT NULL \
             ORDER BY finished_at DESC, id DESC LIMIT 1",
        )
        .bind(company.clone())
        .bind(agent.clone())
        .fetch_optional(self.pool())
        .await?;
        let ids = match &last {
            Some(row) => BTreeSet::from([super::parse_uuid("id", &text(row, "id")?)?]),
            None => BTreeSet::new(),
        };
        let shown = self.readable_run_ids(company_id, scope, &ids).await?;
        let is_hidden = shown.is_empty();
        let used = sqlx::query(
            "SELECT CAST(COALESCE(SUM(amount_sub_cents), 0) AS BIGINT) AS amount, \
               CAST(COALESCE(SUM(input_tokens), 0) AS BIGINT) AS input, \
               CAST(COALESCE(SUM(output_tokens), 0) AS BIGINT) AS output, \
               CAST(COALESCE(SUM(cached_input_tokens), 0) AS BIGINT) AS cached \
             FROM cost_events WHERE company_id = ? AND agent_id = ?",
        )
        .bind(company.clone())
        .bind(agent.clone())
        .fetch_one(self.pool())
        .await?;
        let of_last = |name: &str| match &last {
            Some(row) => opt_text(row, name),
            None => Ok(None),
        };
        let ended = of_last("finished_at")?;
        // A reset takes the last error away.
        let is_past = reset_at.is_some() && ended <= reset_at;
        let of_session = |key: &str| session.map(|session| session[key].clone());
        let updated_at = ended.max(reset_at).unwrap_or_else(|| created_at.clone());
        Ok(json!({
            "agentId": agent,
            "companyId": company,
            "adapterType": text(&row, "adapter_type")?,
            "sessionId": of_session("sessionDisplayId"),
            "sessionDisplayId": of_session("sessionDisplayId"),
            "sessionParamsJson": of_session("sessionParamsJson"),
            "stateJson": {},
            "lastRunId": if is_hidden { None } else { of_last("id")? },
            "lastRunStatus": of_last("status")?,
            "lastError": if is_past || is_hidden { None } else { of_last("error")? },
            "totalInputTokens": int(&used, "input")?,
            "totalOutputTokens": int(&used, "output")?,
            "totalCachedInputTokens": int(&used, "cached")?,
            "totalCostCents": super::cost_spend_cents(int(&used, "amount")?),
            "createdAt": created_at,
            "updatedAt": updated_at,
        }))
    }
}
