//! Templates for the work on cases (W4-36, W4-03). Mirrors TS
//! `services/workflows.ts`.

use serde_json::{Value, json};
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::{Store, StoreError, StoreResult, fmt_time, new_id, now, opt_text, parse_uuid, text};

/// Who writes a template.
#[derive(Debug, Clone, Default)]
pub struct WorkflowWriter {
    pub agent: Option<Uuid>,
    /// The run the agent calls from, if any.
    pub run: Option<Uuid>,
    pub user: Option<String>,
}

fn listed_from(row: &AnyRow) -> StoreResult<Value> {
    Ok(json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "name": text(row, "name")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn workflow_from(row: &AnyRow) -> StoreResult<Value> {
    let mut shown = listed_from(row)?;
    shown["prompt"] = json!(text(row, "prompt")?);
    shown["createdByAgentId"] = json!(opt_text(row, "created_by_agent_id")?);
    shown["createdByUserId"] = json!(opt_text(row, "created_by_user_id")?);
    Ok(shown)
}

impl Store {
    /// By name, without what they say.
    pub async fn workflows(
        &self,
        company: Uuid,
        limit: i64,
        offset: i64,
    ) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id, company_id, name, created_at, updated_at FROM workflows \
             WHERE company_id = ? ORDER BY name, id LIMIT ? OFFSET ?",
        )
        .bind(company.to_string())
        .bind(limit)
        .bind(offset)
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(listed_from).collect()
    }

    pub async fn workflow_company(&self, id: Uuid) -> StoreResult<Option<Uuid>> {
        let company: Option<String> =
            sqlx::query_scalar("SELECT company_id FROM workflows WHERE id = ?")
                .bind(id.to_string())
                .fetch_optional(self.pool())
                .await?;
        company.map(|id| parse_uuid("company_id", &id)).transpose()
    }

    pub async fn workflow(&self, company: Uuid, id: Uuid) -> StoreResult<Option<Value>> {
        let row = sqlx::query("SELECT * FROM workflows WHERE id = ? AND company_id = ?")
            .bind(id.to_string())
            .bind(company.to_string())
            .fetch_optional(self.pool())
            .await?;
        row.as_ref().map(workflow_from).transpose()
    }

    /// Add a template, or change the one with this id. Returns it without
    /// its text. Nothing is written for a run that was cancelled.
    pub async fn save_workflow(
        &self,
        company: Uuid,
        id: Option<Uuid>,
        name: Option<&str>,
        prompt: Option<&str>,
        by: &WorkflowWriter,
    ) -> StoreResult<Value> {
        let gone = || StoreError::NotFound("Workflow not found".to_owned());
        let stamp = fmt_time(now());
        let mut tx = self.begin_write().await?;
        if let Some(run) = by.run {
            let status: Option<String> = sqlx::query_scalar(
                "SELECT status FROM heartbeat_runs \
                 WHERE id = ? AND company_id = ? AND agent_id = ?",
            )
            .bind(run.to_string())
            .bind(company.to_string())
            .bind(by.agent.map(|id| id.to_string()))
            .fetch_optional(&mut *tx)
            .await?;
            if status.is_none_or(|status| status == "cancelled") {
                return Err(StoreError::Conflict("This run was cancelled".to_owned()));
            }
        }
        let row = match id {
            Some(id) => {
                sqlx::query(
                    "UPDATE workflows SET name = COALESCE(?, name), \
                     prompt = COALESCE(?, prompt), updated_at = ? \
                     WHERE id = ? AND company_id = ? RETURNING *",
                )
                .bind(name)
                .bind(prompt)
                .bind(stamp.clone())
                .bind(id.to_string())
                .bind(company.to_string())
                .fetch_optional(&mut *tx)
                .await?
            }
            None => {
                sqlx::query(
                    "INSERT INTO workflows (id, company_id, name, prompt, created_by_agent_id, \
                     created_by_user_id, created_at, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?) RETURNING *",
                )
                .bind(new_id().to_string())
                .bind(company.to_string())
                .bind(name)
                .bind(prompt)
                .bind(by.agent.map(|id| id.to_string()))
                .bind(by.user.clone())
                .bind(stamp.clone())
                .bind(stamp)
                .fetch_optional(&mut *tx)
                .await?
            }
        };
        let row = row.ok_or_else(gone)?;
        let saved = listed_from(&row)?;
        let (kind, actor) = match (by.agent, &by.user) {
            (Some(agent), _) => ("agent", agent.to_string()),
            (None, user) => ("user", user.clone().unwrap_or_else(|| "board".to_owned())),
        };
        let action = match id {
            Some(_) => "workflow.updated",
            None => "workflow.created",
        };
        self.log_activity_on(
            &mut tx,
            company,
            kind,
            &actor,
            action,
            "workflow",
            &text(&row, "id")?,
            by.agent,
            by.run,
            &json!({ "name": saved["name"], "promptChanged": prompt.is_some() }),
        )
        .await?;
        tx.commit().await?;
        Ok(saved)
    }
}
