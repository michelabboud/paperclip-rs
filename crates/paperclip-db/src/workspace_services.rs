//! The programs that keep running in a workspace (W2-40 S3a; TS
//! `persistRuntimeServiceRecord` and its readers in
//! `services/workspace-runtime.ts`): one row for each that is configured.

use serde_json::{Map, Value, json};
use sqlx::{AnyConnection, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use super::project_workspaces::WorkspacePlace;
use super::resource_visibility::WORKSPACE_TASKS;
use super::task_worktrees::{MAKING, is_agreed};
use super::workspace_operations::{Of, runs_on};
use super::{Store, StoreError, StoreResult, fmt_time, new_id, now, opt_json, opt_text, text};

/// In one of these a process may be there.
const LIVE: &str = "('provisioning', 'starting', 'running')";
const COLUMNS: &str = "id, company_id, project_workspace_id, service_name, status, command_id, \
                       reuse_key, port, url, process_identity, used_by_run_id";

/// Whose services: those of the folder of a project, or of the working copy
/// of a task.
#[derive(Debug, Clone, Copy)]
pub enum ServiceSite {
    Project(WorkspacePlace, Uuid),
    Task {
        company_id: Uuid,
        workspace_id: Uuid,
    },
}

impl ServiceSite {
    pub fn company_id(self) -> Uuid {
        match self {
            Self::Project(place, _) => place.company_id,
            Self::Task { company_id, .. } => company_id,
        }
    }

    /// The workspace.
    pub fn id(self) -> Uuid {
        match self {
            Self::Project(_, id) => id,
            Self::Task { workspace_id, .. } => workspace_id,
        }
    }

    fn condition(self) -> &'static str {
        match self {
            Self::Project(..) => "project_workspace_id = ? AND execution_workspace_id IS NULL",
            Self::Task { .. } => "execution_workspace_id = ?",
        }
    }
}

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
    /// The run it was started for. Without one it is there until somebody
    /// stops it.
    pub used_by: Option<Uuid>,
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
    /// It is for one run alone.
    pub ephemeral: bool,
    pub owner_agent_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    /// The run that works with it, which ends it by its stop policy.
    pub used_by: Option<Uuid>,
    /// By which its processes are found, known before it starts.
    pub identity: Value,
}

/// A service that was there for a run, while no run works in its workspace.
#[derive(Debug, Clone)]
pub struct UnusedService {
    pub site: ServiceSite,
    pub folder: Option<String>,
    pub service: WorkspaceService,
    pub ephemeral: bool,
    pub stop_policy: Value,
    /// When the last run there ended.
    pub since: OffsetDateTime,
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
        used_by: id("used_by_run_id")?,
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

/// Why the task cannot be deleted yet. Nobody can reach a workspace any more
/// that held a task which is gone, so nothing may run there then.
pub(super) async fn busy_with_task_on(
    conn: &mut AnyConnection,
    issue_id: Uuid,
) -> StoreResult<Option<&'static str>> {
    let sql = format!(
        "SELECT w.id, EXISTS (SELECT 1 FROM workspace_runtime_services s \
           WHERE s.execution_workspace_id = w.id AND s.status IN {LIVE}) AS live \
         FROM issues i JOIN execution_workspaces w ON w.company_id = i.company_id \
           AND (w.source_issue_id = i.id OR w.id = i.execution_workspace_id \
             OR EXISTS (SELECT 1 FROM json_each(CASE WHEN json_valid(w.metadata_json) \
               THEN w.metadata_json ELSE '{{}}' END, '$.{WORKSPACE_TASKS}') held \
               WHERE held.key = i.id)) \
         WHERE i.id = ?"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(issue_id.to_string())
        .fetch_all(&mut *conn)
        .await?;
    for row in &rows {
        if row.try_get::<i64, _>("live")? != 0 {
            return Ok(Some(
                "Services still run in the workspace of this task. Stop them first.",
            ));
        }
        let id = super::parse_uuid("id", &text(row, "id")?)?;
        if runs_on(conn, Of::Task, id).await? {
            return Ok(Some(
                "A command still runs in the workspace of this task. Try again when it is done.",
            ));
        }
    }
    Ok(None)
}

impl Store {
    /// Where services run and what is set up for them, in the shape of a
    /// workspace of a project. The working copy of a task takes over the
    /// services of the workspace it was made from; which of them run is its
    /// own. `None` when it is closed or not there.
    pub async fn service_workspace(&self, site: ServiceSite) -> StoreResult<Option<Value>> {
        let (company_id, workspace_id) = match site {
            ServiceSite::Project(place, id) => {
                let id = json!(id);
                let all = self.project_workspaces(place).await?;
                return Ok(all.into_iter().find(|row| row["id"] == id));
            }
            ServiceSite::Task {
                company_id,
                workspace_id,
            } => (company_id, workspace_id),
        };
        let row = sqlx::query(
            "SELECT w.provider_type, w.provider_ref, w.repo_url, w.base_ref, w.branch_name, \
               w.project_id, w.project_workspace_id, w.source_issue_id, w.metadata_json, \
               w.opened_at, p.cwd AS project_cwd, p.metadata AS project_metadata, \
               j.execution_workspace_policy AS policy, i.id AS task, i.identifier, i.title, \
               COALESCE(i.workspace_refs_unconfirmed, 1) AS refs_unconfirmed \
             FROM execution_workspaces w LEFT JOIN project_workspaces p \
               ON p.id = w.project_workspace_id AND p.company_id = w.company_id \
             LEFT JOIN projects j ON j.id = w.project_id AND j.company_id = w.company_id \
             LEFT JOIN issues i ON i.id = w.source_issue_id AND i.company_id = w.company_id \
             WHERE w.id = ? AND w.company_id = ? AND w.closed_at IS NULL \
               AND w.status <> 'archived'",
        )
        .bind(workspace_id.to_string())
        .bind(company_id.to_string())
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let metadata = opt_json(&row, "metadata_json")?.unwrap_or_default();
        let config = &metadata["config"];
        let of_project = opt_json(&row, "project_metadata")?.unwrap_or_default();
        let own = Some(&config["workspaceRuntime"]).filter(|own| own.is_object());
        let runtime = own.unwrap_or(&of_project["runtimeConfig"]["workspaceRuntime"]);
        // What a run was given counts; without that, what the project says now.
        let policy = opt_json(&row, "policy")?.unwrap_or_default();
        let strategy = &policy["workspaceStrategy"];
        let applies = policy["enabled"] == true
            && matches!(strategy["type"].as_str(), None | Some("git_worktree"));
        let filled = |value: &Value| {
            let text = value
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty());
            text.map(str::to_owned)
        };
        let before = filled(&config["runtimeProvisionCommand"]).or_else(|| {
            let of_project = applies.then_some(&strategy["runtimeProvisionCommand"]);
            of_project.and_then(filled)
        });
        let shown = |key: &str| opt_text(&row, key);
        Ok(Some(json!({
            "id": workspace_id,
            "providerType": shown("provider_type")?,
            "cwd": shown("provider_ref")?,
            "repoUrl": shown("repo_url")?,
            "repoRef": shown("base_ref")?,
            "defaultRef": metadata["lastBranch"].as_str().map(str::to_owned)
                .or(shown("branch_name")?),
            "sharedWorkspaceKey": null,
            "projectId": shown("project_id")?,
            "projectWorkspaceId": shown("project_workspace_id")?,
            // One the server fetched itself is known by its worktrees alone.
            "projectFolder": shown("project_cwd")?
                .or(metadata["repositoryRoot"].as_str().map(str::to_owned)),
            "repositoryRoot": metadata["repositoryRoot"],
            "sourceIssueId": shown("task")?,
            "sourceIssueIdentifier": shown("identifier")?,
            "sourceIssueTitle": shown("title")?,
            "taskGone": shown("task")?.is_none(),
            "making": shown("opened_at")?.is_none() || metadata[MAKING] == true,
            "agreed": is_agreed(&metadata, row.try_get("refs_unconfirmed")?),
            "runtimeProvisionCommand": before,
            "provisionCommand": filled(&config["provisionCommand"]),
            // Set up for the runs of its task, or for it alone.
            "forRuns": own.is_some(),
            "runtimeConfig": {
                "workspaceRuntime": runtime,
                "desiredState": config["desiredState"],
                "serviceStates": config["serviceStates"],
            },
        })))
    }

    /// The services of a workspace, those it no longer has configured among
    /// them.
    pub async fn services_of(&self, site: ServiceSite) -> StoreResult<Vec<WorkspaceService>> {
        let sql = format!(
            "SELECT {COLUMNS} FROM workspace_runtime_services \
             WHERE company_id = ? AND {} ORDER BY config_index, created_at, id",
            site.condition()
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(site.company_id().to_string())
            .bind(site.id().to_string())
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(service_from).collect()
    }

    pub async fn workspace_services(
        &self,
        company_id: Uuid,
        workspace_id: Uuid,
    ) -> StoreResult<Vec<WorkspaceService>> {
        let place = WorkspacePlace {
            company_id,
            project_id: Uuid::nil(),
            may_name_folder: false,
        };
        self.services_of(ServiceSite::Project(place, workspace_id))
            .await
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
        site: ServiceSite,
        new: &NewWorkspaceService,
    ) -> StoreResult<Uuid> {
        let stamp = fmt_time(now());
        let (from, known) = match site {
            ServiceSite::Project(..) => (
                "id, NULL, NULL, 'project_workspace', id, ?, 'starting', ?, ?, ?, ?, ?, ?, \
                 'local_process', ?, ?, ?, ?, ?, 'unknown', ?, ?, ?, ?, ?, ? \
                 FROM project_workspaces WHERE id = ? AND company_id = ? AND project_id = ?",
                "(project_workspace_id, command_id) \
                 WHERE command_id IS NOT NULL AND project_workspace_id IS NOT NULL \
                   AND execution_workspace_id IS NULL",
            ),
            ServiceSite::Task { .. } => (
                "project_workspace_id, id, source_issue_id, 'execution_workspace', id, ?, \
                 'starting', ?, ?, ?, ?, ?, ?, 'local_process', ?, ?, ?, ?, ?, 'unknown', \
                 ?, ?, ?, ?, ?, ? \
                 FROM execution_workspaces WHERE id = ? AND company_id = ? \
                   AND closed_at IS NULL AND CAST(? AS TEXT) IS NULL",
                "(execution_workspace_id, command_id) \
                 WHERE command_id IS NOT NULL AND execution_workspace_id IS NOT NULL",
            ),
        };
        let project = match site {
            ServiceSite::Project(place, _) => Some(place.project_id.to_string()),
            ServiceSite::Task { .. } => None,
        };
        let sql = format!(
            "INSERT INTO workspace_runtime_services (id, company_id, project_id, \
             project_workspace_id, execution_workspace_id, issue_id, scope_type, scope_id, \
             service_name, status, lifecycle, reuse_key, command, cwd, port, url, provider, \
             owner_agent_id, started_by_run_id, last_used_at, started_at, stop_policy_json, \
             health_status, config_index, command_id, process_identity, created_at, updated_at, \
             used_by_run_id) \
             SELECT ?, company_id, project_id, {from} \
             ON CONFLICT {known} \
             DO UPDATE SET service_name = excluded.service_name, status = excluded.status, \
               lifecycle = excluded.lifecycle, used_by_run_id = excluded.used_by_run_id, \
               reuse_key = excluded.reuse_key, command = excluded.command, cwd = excluded.cwd, \
               port = excluded.port, url = excluded.url, provider = excluded.provider, \
               provider_ref = NULL, process_identity = excluded.process_identity, \
               owner_agent_id = excluded.owner_agent_id, \
               started_by_run_id = excluded.started_by_run_id, \
               last_used_at = excluded.last_used_at, started_at = excluded.started_at, \
               stopped_at = NULL, stop_policy_json = excluded.stop_policy_json, \
               health_status = excluded.health_status, config_index = excluded.config_index, \
               updated_at = excluded.updated_at \
             RETURNING id"
        );
        let id: String = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(new_id().to_string())
            .bind(new.name.clone())
            .bind(if new.ephemeral { "ephemeral" } else { "shared" })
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
            .bind(new.used_by.map(|id| id.to_string()))
            .bind(site.id().to_string())
            .bind(site.company_id().to_string())
            .bind(project)
            .fetch_optional(self.pool())
            .await?
            .ok_or_else(|| StoreError::NotFound("Workspace not found".to_owned()))?;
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

    /// A service runs on with other settings for its end.
    pub async fn keep_service(
        &self,
        id: Uuid,
        used_by: Option<Uuid>,
        stop_policy: &Value,
        ephemeral: bool,
    ) -> StoreResult<()> {
        sqlx::query(
            "UPDATE workspace_runtime_services SET used_by_run_id = ?, stop_policy_json = ?, \
             lifecycle = ? WHERE id = ?",
        )
        .bind(used_by.map(|id| id.to_string()))
        .bind((!stop_policy.is_null()).then(|| stop_policy.to_string()))
        .bind(if ephemeral { "ephemeral" } else { "shared" })
        .bind(id.to_string())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// The working copy a task has.
    pub async fn workspace_of_task(&self, issue_id: Uuid) -> StoreResult<Option<Uuid>> {
        let found: Option<Option<String>> =
            sqlx::query_scalar("SELECT execution_workspace_id FROM issues WHERE id = ?")
                .bind(issue_id.to_string())
                .fetch_optional(self.pool())
                .await?;
        let found = found.flatten();
        found
            .map(|id| super::parse_uuid("execution_workspace_id", &id))
            .transpose()
    }

    /// The services that were there for a run and can end by themselves,
    /// where no run works any more, neither there nor the one that started
    /// them: of one working copy, or of all.
    pub async fn unused_services(
        &self,
        workspace_id: Option<Uuid>,
    ) -> StoreResult<Vec<UnusedService>> {
        const THERE: &str = "FROM heartbeat_runs r WHERE r.issue_id IN ( \
               SELECT w.source_issue_id UNION SELECT i.id FROM issues i \
               WHERE i.execution_workspace_id = w.id AND i.company_id = w.company_id)";
        let columns: Vec<String> = COLUMNS
            .split(", ")
            .map(|name| format!("s.{name}"))
            .collect();
        let sql = format!(
            "SELECT {}, s.execution_workspace_id, s.lifecycle, s.stop_policy_json, \
               w.provider_ref AS folder, \
               COALESCE(NULLIF(MAX(COALESCE((SELECT MAX(r.finished_at) {THERE}), ''), \
                 COALESCE(u.finished_at, '')), ''), s.last_used_at) AS since \
             FROM workspace_runtime_services s \
             JOIN execution_workspaces w ON w.id = s.execution_workspace_id \
             JOIN heartbeat_runs u ON u.id = s.used_by_run_id AND u.status <> 'running' \
             WHERE s.status IN {LIVE} \
               AND (s.lifecycle = 'ephemeral' OR CASE WHEN json_valid(s.stop_policy_json) \
                 THEN json_extract(s.stop_policy_json, '$.type') END \
                 IN ('on_run_finish', 'idle_timeout')) \
               AND (? IS NULL OR w.id = ?) \
               AND NOT EXISTS (SELECT 1 {THERE} AND r.status = 'running') \
               AND NOT EXISTS (SELECT 1 FROM heartbeat_runs h \
                 WHERE h.id = w.working_run_id AND h.status = 'running') \
             ORDER BY w.id, s.config_index, s.id",
            columns.join(", ")
        );
        let one = workspace_id.map(|id| id.to_string());
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(one.clone())
            .bind(one)
            .fetch_all(self.pool())
            .await?;
        let unused = rows.iter().map(|row| {
            let service = service_from(row)?;
            let workspace = text(row, "execution_workspace_id")?;
            Ok(UnusedService {
                site: ServiceSite::Task {
                    company_id: service.company_id,
                    workspace_id: super::parse_uuid("execution_workspace_id", &workspace)?,
                },
                folder: opt_text(row, "folder")?,
                ephemeral: text(row, "lifecycle")? == "ephemeral",
                stop_policy: opt_json(row, "stop_policy_json")?.unwrap_or_default(),
                since: super::parse_time("finished_at", &text(row, "since")?)?,
                service,
            })
        });
        unused.collect()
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
    pub async fn workspaces_with_wanted_services(&self) -> StoreResult<Vec<ServiceSite>> {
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
        let of_projects = rows.iter().map(|row| {
            let place = WorkspacePlace {
                company_id: id(row, "company_id")?,
                project_id: id(row, "project_id")?,
                may_name_folder: false,
            };
            Ok(ServiceSite::Project(place, id(row, "id")?))
        });
        let trees = sqlx::query(
            "SELECT w.id, w.company_id FROM execution_workspaces w \
             JOIN projects p ON p.id = w.project_id AND p.archived_at IS NULL \
             JOIN companies c ON c.id = w.company_id AND c.status <> 'archived' \
             JOIN issues i ON i.id = w.source_issue_id AND i.company_id = w.company_id \
             WHERE w.closed_at IS NULL AND w.status <> 'archived' \
               AND w.provider_type = 'git_worktree' AND w.provider_ref IS NOT NULL \
               AND json_valid(w.metadata_json) \
               AND json_extract(w.metadata_json, '$.config.desiredState') = 'running' \
             ORDER BY w.created_at, w.id",
        )
        .fetch_all(self.pool())
        .await?;
        let of_tasks = trees.iter().map(|row| {
            Ok(ServiceSite::Task {
                company_id: id(row, "company_id")?,
                workspace_id: id(row, "id")?,
            })
        });
        of_projects.chain(of_tasks).collect()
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
        site: ServiceSite,
        next: impl FnOnce(&Value) -> (&'static str, Map<String, Value>),
    ) -> StoreResult<()> {
        let (place, workspace_id) = match site {
            ServiceSite::Project(place, id) => (place, id),
            ServiceSite::Task { .. } => return self.want_services_of_task(site, next).await,
        };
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

    async fn want_services_of_task(
        &self,
        site: ServiceSite,
        next: impl FnOnce(&Value) -> (&'static str, Map<String, Value>),
    ) -> StoreResult<()> {
        let missing = || StoreError::NotFound("Execution workspace not found".to_owned());
        let workspace = self.service_workspace(site).await?.ok_or_else(missing)?;
        let (desired, states) = next(&workspace["runtimeConfig"]);
        // Which there were before go, as they are known by their place.
        let clear = json!({ "config": { "serviceStates": null } });
        let set = json!({ "config": { "desiredState": desired, "serviceStates": states } });
        let saved = sqlx::query(
            "UPDATE execution_workspaces SET metadata_json = json_patch(json_patch( \
               CASE WHEN json_valid(metadata_json) THEN metadata_json ELSE '{}' END, ?), ?), \
             updated_at = ? WHERE id = ? AND closed_at IS NULL",
        )
        .bind(clear.to_string())
        .bind(set.to_string())
        .bind(fmt_time(now()))
        .bind(site.id().to_string())
        .execute(self.pool())
        .await?;
        if saved.rows_affected() == 0 {
            return Err(missing());
        }
        Ok(())
    }
}
