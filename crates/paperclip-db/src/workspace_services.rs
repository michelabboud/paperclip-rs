//! The programs that keep running in a workspace (W2-40 S3a; TS
//! `persistRuntimeServiceRecord` and its readers in
//! `services/workspace-runtime.ts`): one row for each that is configured.

use serde_json::{Map, Value, json};
use sqlx::{AnyConnection, Row};
use uuid::Uuid;

use super::project_workspaces::WorkspacePlace;
use super::{Store, StoreError, StoreResult, fmt_time, new_id, now, opt_json, opt_text, text};

/// In one of these a process may be there.
const LIVE: &str = "('provisioning', 'starting', 'running')";
const COLUMNS: &str = "id, company_id, project_workspace_id, service_name, status, command_id, \
                       reuse_key, port, url, process_identity";

/// What the server knows of a service.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceService {
    pub id: Uuid,
    pub company_id: Uuid,
    pub workspace_id: Option<Uuid>,
    pub name: String,
    pub live: bool,
    pub command_id: Option<String>,
    pub reuse_key: Option<String>,
    pub port: Option<u16>,
    pub url: Option<String>,
    /// Which process it is, as the one who started it wrote it down.
    pub identity: Option<Value>,
}

/// A service that is about to start.
#[derive(Debug, Clone, Default)]
pub struct NewWorkspaceService {
    pub command_id: String,
    pub name: String,
    pub command: String,
    pub cwd: String,
    pub reuse_key: String,
    pub config_index: usize,
    pub port: Option<u16>,
    pub url: Option<String>,
    pub stop_policy: Value,
    pub owner_agent_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    /// By which its processes are found, known before it starts.
    pub identity: Value,
}

/// How a service that ended is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceEnd {
    Stopped,
    Failed,
}

fn service_from(row: &sqlx::any::AnyRow) -> StoreResult<WorkspaceService> {
    let id = |key: &str| -> StoreResult<Option<Uuid>> {
        let value = opt_text(row, key)?;
        value
            .map(|value| super::parse_uuid(key, &value))
            .transpose()
    };
    let missing = || StoreError::InvalidData("id".to_owned(), String::new());
    let status = text(row, "status")?;
    let port: Option<i64> = row.try_get("port")?;
    Ok(WorkspaceService {
        id: id("id")?.ok_or_else(missing)?,
        company_id: id("company_id")?.ok_or_else(missing)?,
        workspace_id: id("project_workspace_id")?,
        name: text(row, "service_name")?,
        live: matches!(status.as_str(), "provisioning" | "starting" | "running"),
        command_id: opt_text(row, "command_id")?,
        reuse_key: opt_text(row, "reuse_key")?,
        port: port.and_then(|port| u16::try_from(port).ok()),
        url: opt_text(row, "url")?,
        identity: opt_json(row, "process_identity")?,
    })
}

/// Whether a service of this workspace may still run.
pub(super) async fn any_live_on(conn: &mut AnyConnection, workspace_id: Uuid) -> StoreResult<bool> {
    let sql = format!(
        "SELECT COUNT(*) FROM workspace_runtime_services WHERE project_workspace_id = ? \
         AND execution_workspace_id IS NULL AND status IN {LIVE}"
    );
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(workspace_id.to_string())
        .fetch_one(&mut *conn)
        .await?;
    Ok(count > 0)
}

impl Store {
    /// The services of the folder of a project, those it no longer has
    /// configured among them.
    pub async fn workspace_services(
        &self,
        company_id: Uuid,
        workspace_id: Uuid,
    ) -> StoreResult<Vec<WorkspaceService>> {
        let sql = format!(
            "SELECT {COLUMNS} FROM workspace_runtime_services \
             WHERE company_id = ? AND project_workspace_id = ? \
               AND execution_workspace_id IS NULL ORDER BY config_index, created_at, id"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company_id.to_string())
            .bind(workspace_id.to_string())
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(service_from).collect()
    }

    /// All services that were running when somebody last looked.
    pub async fn live_workspace_services(&self) -> StoreResult<Vec<WorkspaceService>> {
        let sql = format!(
            "SELECT {COLUMNS} FROM workspace_runtime_services WHERE status IN {LIVE} ORDER BY id"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(service_from).collect()
    }

    /// File a service as starting. It keeps the id it had before.
    pub async fn start_workspace_service(
        &self,
        place: WorkspacePlace,
        workspace_id: Uuid,
        new: &NewWorkspaceService,
    ) -> StoreResult<Uuid> {
        let stamp = fmt_time(now());
        let id: String = sqlx::query_scalar(
            "INSERT INTO workspace_runtime_services (id, company_id, project_id, \
             project_workspace_id, scope_type, scope_id, service_name, status, lifecycle, \
             reuse_key, command, cwd, port, url, provider, owner_agent_id, started_by_run_id, \
             last_used_at, started_at, stop_policy_json, health_status, config_index, command_id, \
             process_identity, created_at, updated_at) \
             SELECT ?, company_id, project_id, id, 'project_workspace', id, ?, 'starting', \
               'shared', ?, ?, ?, ?, ?, 'local_process', ?, ?, ?, ?, ?, 'unknown', ?, ?, ?, ?, ? \
             FROM project_workspaces WHERE id = ? AND project_id = ? AND company_id = ? \
             ON CONFLICT (project_workspace_id, command_id) \
               WHERE command_id IS NOT NULL AND project_workspace_id IS NOT NULL \
                 AND execution_workspace_id IS NULL \
             DO UPDATE SET service_name = excluded.service_name, status = excluded.status, \
               reuse_key = excluded.reuse_key, command = excluded.command, cwd = excluded.cwd, \
               port = excluded.port, url = excluded.url, provider = excluded.provider, \
               provider_ref = NULL, process_identity = excluded.process_identity, \
               owner_agent_id = excluded.owner_agent_id, \
               started_by_run_id = excluded.started_by_run_id, \
               last_used_at = excluded.last_used_at, started_at = excluded.started_at, \
               stopped_at = NULL, stop_policy_json = excluded.stop_policy_json, \
               health_status = excluded.health_status, config_index = excluded.config_index, \
               updated_at = excluded.updated_at \
             RETURNING id",
        )
        .bind(new_id().to_string())
        .bind(new.name.clone())
        .bind(new.reuse_key.clone())
        .bind(new.command.clone())
        .bind(new.cwd.clone())
        .bind(new.port.map(i64::from))
        .bind(new.url.clone())
        .bind(new.owner_agent_id.map(|id| id.to_string()))
        .bind(new.run_id.map(|id| id.to_string()))
        .bind(&stamp)
        .bind(&stamp)
        .bind((!new.stop_policy.is_null()).then(|| new.stop_policy.to_string()))
        .bind(i64::try_from(new.config_index).unwrap_or(i64::MAX))
        .bind(new.command_id.clone())
        .bind(new.identity.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .bind(workspace_id.to_string())
        .bind(place.project_id.to_string())
        .bind(place.company_id.to_string())
        .fetch_optional(self.pool())
        .await?
        .ok_or_else(|| StoreError::NotFound("Project workspace not found".to_owned()))?;
        super::parse_uuid("id", &id)
    }

    /// Write down which process runs the service.
    pub async fn note_service_process(
        &self,
        id: Uuid,
        pid: i32,
        identity: &Value,
    ) -> StoreResult<()> {
        let noted = sqlx::query(
            "UPDATE workspace_runtime_services SET provider_ref = ?, process_identity = ?, \
             updated_at = ? WHERE id = ? AND status = 'starting'",
        )
        .bind(pid.to_string())
        .bind(identity.to_string())
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(self.pool())
        .await?;
        if noted.rows_affected() == 0 {
            return Err(StoreError::NotFound("Runtime service not found".to_owned()));
        }
        Ok(())
    }

    /// The service runs. `healthy` when it was asked and answered. Not when
    /// somebody else has filed its end meanwhile.
    pub async fn service_runs(&self, id: Uuid, healthy: Option<bool>) -> StoreResult<bool> {
        let health = match healthy {
            Some(true) => "healthy",
            Some(false) => "unhealthy",
            None => "unknown",
        };
        let stamp = fmt_time(now());
        let sql = format!(
            "UPDATE workspace_runtime_services SET status = 'running', health_status = ?, \
             last_used_at = ?, updated_at = ? WHERE id = ? AND status IN {LIVE}"
        );
        let noted = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(health)
            .bind(&stamp)
            .bind(&stamp)
            .bind(id.to_string())
            .execute(self.pool())
            .await?;
        Ok(noted.rows_affected() > 0)
    }

    /// Whether a service that runs still answers, while the row tells of the
    /// process of `identity`.
    pub async fn note_service_health(
        &self,
        id: Uuid,
        identity: &Value,
        healthy: bool,
    ) -> StoreResult<()> {
        let health = if healthy { "healthy" } else { "unhealthy" };
        sqlx::query(
            "UPDATE workspace_runtime_services SET health_status = ?, updated_at = ? \
             WHERE id = ? AND process_identity = ? AND status = 'running' AND health_status <> ?",
        )
        .bind(health)
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .bind(identity.to_string())
        .bind(health)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// The workspaces with a folder of which some services should run, but
    /// none of what was deleted, which is kept as archived.
    pub async fn workspaces_with_wanted_services(
        &self,
    ) -> StoreResult<Vec<(WorkspacePlace, Uuid)>> {
        let rows = sqlx::query(
            "SELECT w.id, w.project_id, w.company_id FROM project_workspaces w \
             JOIN projects p ON p.id = w.project_id AND p.archived_at IS NULL \
             JOIN companies c ON c.id = w.company_id AND c.status <> 'archived' \
             WHERE w.cwd IS NOT NULL AND json_valid(w.metadata) \
               AND json_extract(w.metadata, '$.runtimeConfig.desiredState') = 'running' \
             ORDER BY w.created_at, w.id",
        )
        .fetch_all(self.pool())
        .await?;
        let id = |row: &sqlx::any::AnyRow, key: &'static str| -> StoreResult<Uuid> {
            super::parse_uuid(key, &text(row, key)?)
        };
        rows.iter()
            .map(|row| {
                let place = WorkspacePlace {
                    company_id: id(row, "company_id")?,
                    project_id: id(row, "project_id")?,
                    may_name_folder: false,
                };
                Ok((place, id(row, "id")?))
            })
            .collect()
    }

    /// The service is gone. With an `identity`, only while the row still
    /// tells of that process. Whether that was so.
    pub async fn service_ended(
        &self,
        id: Uuid,
        identity: Option<&Value>,
        end: ServiceEnd,
    ) -> StoreResult<bool> {
        let (status, health) = match end {
            ServiceEnd::Stopped => ("stopped", "unknown"),
            ServiceEnd::Failed => ("failed", "unhealthy"),
        };
        let stamp = fmt_time(now());
        let identity = identity.map(Value::to_string);
        let sql = format!(
            "UPDATE workspace_runtime_services SET status = ?, health_status = ?, \
             stopped_at = ?, provider_ref = NULL, process_identity = NULL, updated_at = ? \
             WHERE id = ? AND (? IS NULL OR (process_identity = ? AND status IN {LIVE}))"
        );
        let ended = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(status)
            .bind(health)
            .bind(&stamp)
            .bind(&stamp)
            .bind(id.to_string())
            .bind(identity.clone())
            .bind(identity)
            .execute(self.pool())
            .await?;
        Ok(ended.rows_affected() > 0)
    }

    /// Which services should run from now on. `next` says it, in one word and
    /// by their place in the list, from the settings that are saved at that
    /// moment. What else is saved of the workspace stays as it is.
    pub async fn want_workspace_services(
        &self,
        place: WorkspacePlace,
        workspace_id: Uuid,
        next: impl FnOnce(&Value) -> (&'static str, Map<String, Value>),
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let saved: Option<String> = sqlx::query_scalar(
            "SELECT COALESCE(metadata, '{}') FROM project_workspaces \
             WHERE id = ? AND project_id = ? AND company_id = ?",
        )
        .bind(workspace_id.to_string())
        .bind(place.project_id.to_string())
        .bind(place.company_id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let missing = || StoreError::NotFound("Project workspace not found".to_owned());
        let saved = serde_json::from_str::<Value>(&saved.ok_or_else(missing)?);
        let mut metadata = saved.ok().filter(Value::is_object).unwrap_or(json!({}));
        if !metadata["runtimeConfig"].is_object() {
            metadata["runtimeConfig"] = json!({});
        }
        let (desired, states) = next(&metadata["runtimeConfig"]);
        metadata["runtimeConfig"]["desiredState"] = json!(desired);
        metadata["runtimeConfig"]["serviceStates"] = json!(states);
        sqlx::query("UPDATE project_workspaces SET metadata = ?, updated_at = ? WHERE id = ?")
            .bind(metadata.to_string())
            .bind(fmt_time(now()))
            .bind(workspace_id.to_string())
            .execute(&mut *tx)
            .await?;
        Ok(tx.commit().await?)
    }
}
