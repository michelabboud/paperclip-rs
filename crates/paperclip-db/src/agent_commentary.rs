//! What agents say about their work (P95; TS `services/agent-commentary.ts`
//! and `services/agent-commentary-reader.ts`).

use paperclip_domain::now;
use serde_json::{Value, json};
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::automation::ask;
use super::resource_visibility::{ReadCondition, ReadScope, commentary_read_condition};
use super::{Store, StoreResult, fmt_time, int, like_escape, new_id, opt_text, text};

/// So much of a text is shown in a list.
const PREVIEW: usize = 280;

#[derive(Debug, Clone, Copy)]
pub struct NewCommentary<'a> {
    pub company: Uuid,
    pub agent: Uuid,
    pub run: Uuid,
    /// `complaint` or `suggestion`.
    pub kind: &'a str,
    /// Without secrets.
    pub body: &'a str,
    pub key: &'a str,
    /// Of what was sent.
    pub hash: &'a str,
}

#[derive(Debug)]
pub enum Filed {
    /// What the agent is told.
    There(Value),
    /// The run may not say anything, or not any more.
    NotNow,
    /// The key was used for another text.
    OtherText,
}

/// Which entries are wanted. All that is given has to hold.
#[derive(Debug, Clone, Default)]
pub struct CommentaryFilter {
    pub agent: Option<Uuid>,
    pub kind: Option<String>,
    pub words: Option<String>,
    pub limit: i64,
    pub offset: i64,
}

fn receipt(id: &str, kind: &str, at: &str, is_again: bool) -> Value {
    json!({ "id": id, "kind": kind, "createdAt": at, "replayed": is_again })
}

const FROM: &str = "FROM agent_commentary ac \
     JOIN agents a ON a.id = ac.agent_id AND a.company_id = ac.company_id \
     LEFT JOIN issues t ON t.id = ac.issue_id AND t.company_id = ac.company_id";

fn entry(row: &AnyRow) -> StoreResult<Value> {
    let task = match opt_text(row, "task_id")? {
        None => Value::Null,
        Some(id) => json!({
            "id": id,
            "identifier": opt_text(row, "task_identifier")?,
            "title": text(row, "task_title")?,
        }),
    };
    Ok(json!({
        "id": text(row, "id")?,
        "kind": text(row, "kind")?,
        "createdAt": text(row, "created_at")?,
        "agent": {
            "id": text(row, "agent_id")?,
            "name": text(row, "agent_name")?,
            "icon": opt_text(row, "agent_icon")?,
        },
        "runId": text(row, "run_id")?,
        "task": task,
        "preview": text(row, "preview")?,
    }))
}

fn columns() -> String {
    format!(
        "ac.id, ac.kind, ac.created_at, ac.run_id, a.id AS agent_id, a.name AS agent_name, \
         a.icon AS agent_icon, t.id AS task_id, t.identifier AS task_identifier, \
         t.title AS task_title, SUBSTR(ac.body, 1, {PREVIEW}) AS preview"
    )
}

impl Store {
    /// Keep what an agent says in a run that works now.
    pub async fn file_commentary(&self, new: NewCommentary<'_>) -> StoreResult<Filed> {
        let (company, agent, run) = (
            new.company.to_string(),
            new.agent.to_string(),
            new.run.to_string(),
        );
        let mut tx = self.begin_write().await?;
        // The task before the run, as everything else that takes both does.
        let (lock, lock_run) = if self.sqlite {
            ("", "")
        } else {
            (" FOR UPDATE", " FOR UPDATE OF r")
        };
        let task: Option<Option<String>> = sqlx::query_scalar(
            "SELECT issue_id FROM heartbeat_runs WHERE id = ? AND company_id = ? AND agent_id = ?",
        )
        .bind(run.clone())
        .bind(company.clone())
        .bind(agent.clone())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(task) = task else {
            return Ok(Filed::NotNow);
        };
        if let Some(task) = &task {
            let sql = format!("SELECT id FROM issues WHERE id = ? AND company_id = ?{lock}");
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(task.clone())
                .bind(company.clone())
                .fetch_optional(&mut *tx)
                .await?;
        }
        let may = format!(
            "SELECT r.issue_id FROM heartbeat_runs r \
             JOIN agents a ON a.id = r.agent_id AND a.company_id = r.company_id \
             LEFT JOIN issues i ON i.id = r.issue_id AND i.company_id = r.company_id \
             WHERE r.id = ? AND r.company_id = ? AND r.agent_id = ? AND r.status = 'running' \
               AND a.status NOT IN ('paused', 'terminated', 'pending_approval', 'error') \
               AND (r.scope_kind = 'company' OR i.id IS NOT NULL) \
               AND (i.execution_run_id IS NULL OR i.execution_run_id = r.id){lock_run}"
        );
        let found = sqlx::query(sqlx::AssertSqlSafe(may))
            .bind(run.clone())
            .bind(company.clone())
            .bind(agent.clone())
            .fetch_optional(&mut *tx)
            .await?;
        let Some(found) = found else {
            return Ok(Filed::NotNow);
        };
        if opt_text(&found, "issue_id")? != task {
            return Ok(Filed::NotNow);
        }
        let before = sqlx::query(
            "SELECT id, kind, created_at, payload_hash FROM agent_commentary \
             WHERE company_id = ? AND run_id = ? AND idempotency_key = ?",
        )
        .bind(company.clone())
        .bind(run.clone())
        .bind(new.key.to_owned())
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(before) = before {
            if text(&before, "payload_hash")? != new.hash {
                return Ok(Filed::OtherText);
            }
            let (id, kind) = (text(&before, "id")?, text(&before, "kind")?);
            let at = text(&before, "created_at")?;
            return Ok(Filed::There(receipt(&id, &kind, &at, true)));
        }
        let (id, at) = (new_id().to_string(), fmt_time(now()));
        sqlx::query(
            "INSERT INTO agent_commentary (id, company_id, agent_id, run_id, issue_id, kind, \
               body, idempotency_key, payload_hash, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.clone())
        .bind(company)
        .bind(agent.clone())
        .bind(run)
        .bind(task)
        .bind(new.kind.to_owned())
        .bind(new.body.to_owned())
        .bind(new.key.to_owned())
        .bind(new.hash.to_owned())
        .bind(at.clone())
        .execute(&mut *tx)
        .await?;
        self.log_activity_on(
            &mut tx,
            new.company,
            "agent",
            &agent,
            "agent.commentary_submitted",
            "agent_commentary",
            &id,
            Some(new.agent),
            Some(new.run),
            &json!({ "kind": new.kind }),
        )
        .await?;
        tx.commit().await?;
        Ok(Filed::There(receipt(&id, new.kind, &at, false)))
    }

    /// One page of the newest entries that `scope` may read, and how many
    /// there are of them.
    pub async fn commentary_page(
        &self,
        company: Uuid,
        filter: &CommentaryFilter,
        scope: &ReadScope,
    ) -> StoreResult<(Vec<Value>, i64)> {
        let ReadCondition { sql, binds } = commentary_read_condition("ac", scope);
        let mut wanted = format!("{FROM} WHERE ac.company_id = ? AND {sql}");
        let mut values = vec![company.to_string()];
        values.extend(binds);
        if let Some(agent) = &filter.agent {
            wanted.push_str(" AND ac.agent_id = ?");
            values.push(agent.to_string());
        }
        if let Some(kind) = &filter.kind {
            wanted.push_str(" AND ac.kind = ?");
            values.push(kind.clone());
        }
        if let Some(words) = &filter.words {
            // SQLite knows the small letters of ASCII only.
            wanted
                .push_str(" AND (LOWER(ac.body) LIKE ? ESCAPE '\\' OR ac.body LIKE ? ESCAPE '\\')");
            values.push(format!("%{}%", like_escape(&words.to_lowercase())));
            values.push(format!("%{}%", like_escape(words)));
        }
        let count = format!("SELECT COUNT(*) AS total {wanted}");
        let total = ask!(count, values.clone()).fetch_one(self.pool()).await?;
        let page = format!(
            "SELECT {} {wanted} ORDER BY ac.created_at DESC, ac.id DESC LIMIT {} OFFSET {}",
            columns(),
            filter.limit,
            filter.offset
        );
        let rows = ask!(page, values).fetch_all(self.pool()).await?;
        let entries: StoreResult<Vec<Value>> = rows.iter().map(entry).collect();
        Ok((entries?, int(&total, "total")?))
    }

    /// One entry with its whole text.
    pub async fn commentary_entry(
        &self,
        company: Uuid,
        id: Uuid,
        scope: &ReadScope,
    ) -> StoreResult<Option<Value>> {
        let ReadCondition { sql, binds } = commentary_read_condition("ac", scope);
        let sql = format!(
            "SELECT {}, ac.body {FROM} WHERE ac.company_id = ? AND ac.id = ? AND {sql}",
            columns()
        );
        let mut values = vec![company.to_string(), id.to_string()];
        values.extend(binds);
        let Some(row) = ask!(sql, values).fetch_optional(self.pool()).await? else {
            return Ok(None);
        };
        let mut shown = entry(&row)?;
        shown["body"] = json!(text(&row, "body")?);
        Ok(Some(shown))
    }
}
