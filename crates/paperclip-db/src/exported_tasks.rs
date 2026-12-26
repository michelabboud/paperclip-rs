//! Reads what an export has of projects and tasks (P86), for one reader. There
//! may be many tasks, so that each kind of thing is asked for once for some of
//! them.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::resource_visibility::{ReadScope, issue_read_condition, project_read_condition};
use super::{
    Store, StoreError, StoreResult, int, kept_with_comment, opt_json_or_null, opt_text, text,
};

/// What tasks have, by their ids.
type OfTasks = HashMap<String, Vec<Value>>;

/// What some tasks have besides their heads.
#[derive(Debug, Default)]
pub struct ExportedParts {
    pub descriptions: HashMap<String, String>,
    /// Oldest first.
    pub comments: OfTasks,
    pub documents: OfTasks,
    pub products: OfTasks,
}

/// What holds for all tasks of a company.
#[derive(Debug, Default)]
pub struct ExportedLinks {
    /// What each task waits for.
    pub blockers: HashMap<String, Vec<String>>,
    pub labels: OfTasks,
    pub monitors: HashMap<String, Value>,
    pub with_files: HashSet<String>,
}

fn comment(row: &AnyRow) -> StoreResult<Value> {
    // As they are shown in the task.
    Ok(paperclip_domain::redaction::redact_value(&json!({
        "id": text(row, "id")?,
        "authorAgentId": opt_text(row, "author_agent_id")?,
        "authorType": opt_text(row, "author_type")?,
        "body": text(row, "body")?,
        "presentation": kept_with_comment(row, "presentation")?,
        "metadata": kept_with_comment(row, "metadata")?,
        "sourceTrust": opt_json_or_null(row, "source_trust")?,
        "createdAt": text(row, "created_at")?,
    })))
}

fn document(row: &AnyRow) -> StoreResult<Value> {
    Ok(json!({
        "key": text(row, "key")?,
        "title": opt_text(row, "title")?,
        "format": text(row, "format")?,
        "body": text(row, "latest_body")?,
        "sourceTrust": opt_json_or_null(row, "source_trust")?,
    }))
}

fn product(row: &AnyRow) -> StoreResult<Value> {
    Ok(json!({
        "type": text(row, "type")?,
        "provider": text(row, "provider")?,
        "externalId": opt_text(row, "external_id")?,
        "title": text(row, "title")?,
        "url": opt_text(row, "url")?,
        "status": text(row, "status")?,
        "reviewState": text(row, "review_state")?,
        "isPrimary": int(row, "is_primary")? == 1,
        "healthStatus": text(row, "health_status")?,
        "summary": opt_text(row, "summary")?,
        "metadata": opt_json_or_null(row, "metadata")?,
        "sourceTrust": opt_json_or_null(row, "source_trust")?,
    }))
}

impl Store {
    /// The routines that agents of Paperclip bring.
    pub async fn built_in_routine_ids(&self, company: Uuid) -> StoreResult<HashSet<String>> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM routines WHERE company_id = ? AND origin_kind = ? \
             UNION SELECT resource_id FROM built_in_managed_resources \
             WHERE company_id = ? AND resource_kind = 'routine'",
        )
        .bind(company.to_string())
        .bind(super::built_in_agents::ROUTINE_ORIGIN)
        .bind(company.to_string())
        .fetch_all(self.pool())
        .await?;
        Ok(ids.into_iter().collect())
    }

    /// The projects that a reader may open and that are not put away.
    pub async fn projects_to_export(
        &self,
        company: Uuid,
        scope: &ReadScope,
    ) -> StoreResult<Vec<Value>> {
        let condition = project_read_condition("projects", scope);
        let sql = format!(
            "SELECT id, name, description, status, lead_agent_id, target_date, color, icon, env, \
             execution_workspace_policy FROM projects \
             WHERE company_id = ? AND archived_at IS NULL AND {} ORDER BY created_at, id",
            condition.sql
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(company.to_string());
        for value in condition.binds {
            query = query.bind(value);
        }
        let mut places = self.places_to_export(company).await?;
        let rows = query.fetch_all(self.pool()).await?;
        let read = |row: &AnyRow| {
            let id = text(row, "id")?;
            let places = places.remove(&id).unwrap_or_default();
            Ok(json!({
                "id": id,
                "name": text(row, "name")?,
                "description": opt_text(row, "description")?,
                "status": text(row, "status")?,
                "leadAgentId": opt_text(row, "lead_agent_id")?,
                "targetDate": opt_text(row, "target_date")?,
                "color": opt_text(row, "color")?,
                "icon": opt_text(row, "icon")?,
                "env": opt_json_or_null(row, "env")?,
                "policy": opt_json_or_null(row, "execution_workspace_policy")?,
                "workspaces": places,
            }))
        };
        rows.iter().map(read).collect()
    }

    /// Where the work of each project is.
    async fn places_to_export(&self, company: Uuid) -> StoreResult<OfTasks> {
        let rows = sqlx::query(
            "SELECT id, project_id, name, source_type, repo_url, repo_ref, default_ref, \
             visibility, setup_command, cleanup_command, metadata, is_primary \
             FROM project_workspaces WHERE company_id = ? ORDER BY created_at, id",
        )
        .bind(company.to_string())
        .fetch_all(self.pool())
        .await?;
        let mut all = OfTasks::new();
        for row in &rows {
            all.entry(text(row, "project_id")?)
                .or_default()
                .push(json!({
                    "id": text(row, "id")?,
                    "name": text(row, "name")?,
                    "sourceType": opt_text(row, "source_type")?,
                    "repoUrl": opt_text(row, "repo_url")?,
                    "repoRef": opt_text(row, "repo_ref")?,
                    "defaultRef": opt_text(row, "default_ref")?,
                    "visibility": opt_text(row, "visibility")?,
                    "setupCommand": opt_text(row, "setup_command")?,
                    "cleanupCommand": opt_text(row, "cleanup_command")?,
                    "metadata": opt_json_or_null(row, "metadata")?,
                    "isPrimary": int(row, "is_primary")? == 1,
                }));
        }
        Ok(all)
    }

    /// The heads of the tasks that a reader may open, as lists show them.
    pub async fn tasks_to_export(
        &self,
        company: Uuid,
        scope: &ReadScope,
    ) -> StoreResult<Vec<Value>> {
        let condition = issue_read_condition("issues", scope);
        let sql = format!(
            "SELECT id, project_id, parent_id, project_workspace_id, title, identifier, status, \
             priority, assignee_agent_id, billing_code, created_at, updated_at, started_at, \
             completed_at, cancelled_at, \
             CASE WHEN execution_workspace_settings IS NULL THEN 0 ELSE 1 END AS has_settings \
             FROM issues WHERE company_id = ? AND hidden_at IS NULL AND scope <> 'channel' \
             AND {} ORDER BY created_at, id",
            condition.sql
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(company.to_string());
        for value in condition.binds {
            query = query.bind(value);
        }
        let read = |row: &AnyRow| {
            Ok(json!({
                "id": text(row, "id")?,
                "projectId": opt_text(row, "project_id")?,
                "parentId": opt_text(row, "parent_id")?,
                "workspaceId": opt_text(row, "project_workspace_id")?,
                "title": text(row, "title")?,
                "identifier": opt_text(row, "identifier")?,
                "status": text(row, "status")?,
                "priority": text(row, "priority")?,
                "assigneeAgentId": opt_text(row, "assignee_agent_id")?,
                "billingCode": opt_text(row, "billing_code")?,
                "createdAt": text(row, "created_at")?,
                "updatedAt": text(row, "updated_at")?,
                "startedAt": opt_text(row, "started_at")?,
                "completedAt": opt_text(row, "completed_at")?,
                "cancelledAt": opt_text(row, "cancelled_at")?,
                "hasSettings": int(row, "has_settings")? == 1,
            }))
        };
        let rows = query.fetch_all(self.pool()).await?;
        rows.iter().map(read).collect()
    }

    /// Which tasks wait for which, their labels and what is watched.
    pub async fn links_to_export(&self, company: Uuid) -> StoreResult<ExportedLinks> {
        let mut all = ExportedLinks::default();
        let company = company.to_string();
        let rows = sqlx::query(
            "SELECT issue_id, related_issue_id FROM issue_relations \
             WHERE company_id = ? AND type = 'blocks' ORDER BY created_at, id",
        )
        .bind(company.clone())
        .fetch_all(self.pool())
        .await?;
        for row in &rows {
            let waits = all.blockers.entry(text(row, "related_issue_id")?);
            waits.or_default().push(text(row, "issue_id")?);
        }
        let rows = sqlx::query(
            "SELECT t.issue_id, l.name, l.color FROM issue_labels t \
             JOIN labels l ON l.id = t.label_id WHERE t.company_id = ? ORDER BY l.name, l.id",
        )
        .bind(company.clone())
        .fetch_all(self.pool())
        .await?;
        for row in &rows {
            let label = json!({ "name": text(row, "name")?, "color": text(row, "color")? });
            let of = all.labels.entry(text(row, "issue_id")?);
            of.or_default().push(label);
        }
        let rows = sqlx::query(
            "SELECT issue_id, status, notes, scheduled_by FROM task_monitors WHERE company_id = ?",
        )
        .bind(company.clone())
        .fetch_all(self.pool())
        .await?;
        for row in &rows {
            let monitor = json!({
                "notes": opt_text(row, "notes")?,
                "scheduledBy": opt_text(row, "scheduled_by")?,
                "hadSchedule": text(row, "status")? != "cleared",
            });
            all.monitors.insert(text(row, "issue_id")?, monitor);
        }
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT issue_id FROM issue_attachments WHERE company_id = ?",
        )
        .bind(company)
        .fetch_all(self.pool())
        .await?;
        all.with_files = ids.into_iter().collect();
        Ok(all)
    }

    /// The texts of these tasks, of which there are not too many at once.
    pub async fn parts_to_export(
        &self,
        company: Uuid,
        tasks: &[String],
    ) -> StoreResult<ExportedParts> {
        let mut all = ExportedParts::default();
        let sql = "SELECT id AS issue_id, description FROM issues \
                   WHERE description IS NOT NULL AND company_id = ? AND id";
        for row in &self.rows_of(sql, "id", company, tasks).await? {
            let words = text(row, "description")?;
            all.descriptions.insert(text(row, "issue_id")?, words);
        }
        let group = |rows: &[AnyRow], read: fn(&AnyRow) -> StoreResult<Value>| {
            let mut of = OfTasks::new();
            for row in rows {
                let task = of.entry(text(row, "issue_id")?);
                task.or_default().push(read(row)?);
            }
            Ok::<_, StoreError>(of)
        };
        let sql = "SELECT issue_id, id, author_agent_id, author_type, body, presentation, \
                   metadata, source_trust, created_at FROM issue_comments \
                   WHERE deleted_at IS NULL AND company_id = ? AND issue_id";
        let rows = self.rows_of(sql, "created_at, id", company, tasks).await?;
        all.comments = group(&rows, comment)?;
        let sql = "SELECT t.issue_id, t.key, d.title, d.format, d.latest_body, d.source_trust \
                   FROM issue_documents t JOIN documents d ON d.id = t.document_id \
                   WHERE t.company_id = ? AND t.issue_id";
        let rows = self.rows_of(sql, "t.key, t.id", company, tasks).await?;
        all.documents = group(&rows, document)?;
        let sql = "SELECT issue_id, type, provider, external_id, title, url, status, \
                   review_state, is_primary, health_status, summary, metadata, source_trust \
                   FROM issue_work_products WHERE company_id = ? AND issue_id";
        let order = "is_primary DESC, updated_at DESC, id";
        let rows = self.rows_of(sql, order, company, tasks).await?;
        all.products = group(&rows, product)?;
        Ok(all)
    }

    /// What the query, which ends with the name of a column, finds for these
    /// tasks.
    async fn rows_of(
        &self,
        sql: &'static str,
        order: &'static str,
        company: Uuid,
        tasks: &[String],
    ) -> StoreResult<Vec<AnyRow>> {
        if tasks.is_empty() {
            return Ok(Vec::new());
        }
        let marks = vec!["?"; tasks.len()].join(", ");
        let sql = format!("{sql} IN ({marks}) ORDER BY {order}");
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(company.to_string());
        for task in tasks {
            query = query.bind(task.clone());
        }
        Ok(query.fetch_all(self.pool()).await?)
    }
}
