//! Paperclip store.
//!
//! One portable query set over sqlx `AnyPool`: embedded SQLite for
//! zero-config dev, Postgres for production. All ids are UUID TEXT,
//! timestamps RFC3339 UTC TEXT, money INTEGER 10^-7-cent units — see
//! `migrations/0001_phase1.sql` for the schema contract and the deliberate
//! deviations from upstream Drizzle DDL.
//!
//! Atomic checkout is a single conditional UPDATE
//! (`WHERE checkout_run_id IS NULL AND execution_run_id IS NULL AND …`);
//! correctness never depends on application-level read-then-write.

// Store methods mirror upstream service signatures (company-scoped params);
// grouping them into param structs is deferred churn, not correctness.
#![allow(clippy::too_many_arguments)]

use std::str::FromStr;

use paperclip_domain::{
    AdapterType, Agent, AgentRole, AgentStatus, Approval, ApprovalStatus, ApprovalType, Company,
    CompanyStatus, CostEvent, Goal, GoalLevel, GoalStatus, HeartbeatRun, HeartbeatRunStatus, Issue,
    IssuePriority, IssueStatus, Project, ProjectStatus, format_issue_identifier, new_id, now,
};
use serde_json::Value;
use sqlx::AnyPool;
use sqlx::{Executor, Row};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

/// Embedded migration set, applied in order; the ledger row name is the
/// gate, so a database at 0001 picks up 0002+ on next connect.
const MIGRATIONS: &[(&str, &str)] = &[
    ("0001_phase1", include_str!("../migrations/0001_phase1.sql")),
    ("0002_auth", include_str!("../migrations/0002_auth.sql")),
    (
        "0003_secrets",
        include_str!("../migrations/0003_secrets.sql"),
    ),
    (
        "0004_run_token",
        include_str!("../migrations/0004_run_token.sql"),
    ),
    (
        "0005_auth_hardening",
        include_str!("../migrations/0005_auth_hardening.sql"),
    ),
    (
        "0006_plugin_state",
        include_str!("../migrations/0006_plugin_state.sql"),
    ),
    (
        "0007_plugin_entities",
        include_str!("../migrations/0007_plugin_entities.sql"),
    ),
    (
        "0008_approval_links_comments",
        include_str!("../migrations/0008_approval_links_comments.sql"),
    ),
    (
        "0009_environments",
        include_str!("../migrations/0009_environments.sql"),
    ),
    (
        "0010_issue_documents",
        include_str!("../migrations/0010_issue_documents.sql"),
    ),
    (
        "0011_issue_thread_interactions",
        include_str!("../migrations/0011_issue_thread_interactions.sql"),
    ),
    (
        "0012_user_workspace_preferences",
        include_str!("../migrations/0012_user_workspace_preferences.sql"),
    ),
    (
        "0013_plugin_configs",
        include_str!("../migrations/0013_plugin_configs.sql"),
    ),
    (
        "0014_company_skills",
        include_str!("../migrations/0014_company_skills.sql"),
    ),
    (
        "0015_execution_workspaces",
        include_str!("../migrations/0015_execution_workspaces.sql"),
    ),
    (
        "0016_issue_question_deliveries",
        include_str!("../migrations/0016_issue_question_deliveries.sql"),
    ),
    (
        "0017_environments_hardening",
        include_str!("../migrations/0017_environments_hardening.sql"),
    ),
    (
        "0018_plugin_lifecycle_inbox",
        include_str!("../migrations/0018_plugin_lifecycle_inbox.sql"),
    ),
];

/// Store errors. Database details (SQL text, driver messages) are kept in
/// `Database` for operator logs; API layers map variants to HTTP codes and
/// never echo raw SQL to clients.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("invalid stored value for {0}: {1}")]
    InvalidData(String, String),
    #[error("invalid JSON stored for {0}: {1}")]
    InvalidJson(String, String),
}

pub type StoreResult<T> = Result<T, StoreError>;

fn fmt_time(value: OffsetDateTime) -> String {
    // Canonical form: UTC, fixed millisecond width, trailing Z. Lexical
    // order then equals chronological order on both engines, which the
    // due-trigger scan and month windows rely on.
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("OffsetDateTime formats canonically")
}

fn parse_time(what: &str, value: &str) -> StoreResult<OffsetDateTime> {
    OffsetDateTime::parse(value, &Rfc3339)
        .map_err(|_| StoreError::InvalidData(what.to_owned(), value.to_owned()))
}

fn parse_uuid(what: &str, value: &str) -> StoreResult<Uuid> {
    Uuid::parse_str(value).map_err(|_| StoreError::InvalidData(what.to_owned(), value.to_owned()))
}

fn text(row: &sqlx::any::AnyRow, column: &str) -> StoreResult<String> {
    row.try_get::<String, _>(column)
        .map_err(|e| StoreError::InvalidData(column.to_owned(), e.to_string()))
}

fn opt_text(row: &sqlx::any::AnyRow, column: &str) -> StoreResult<Option<String>> {
    row.try_get::<Option<String>, _>(column)
        .map_err(|e| StoreError::InvalidData(column.to_owned(), e.to_string()))
}

fn int(row: &sqlx::any::AnyRow, column: &str) -> StoreResult<i64> {
    row.try_get::<i64, _>(column)
        .map_err(|e| StoreError::InvalidData(column.to_owned(), e.to_string()))
}

fn opt_int(row: &sqlx::any::AnyRow, column: &str) -> StoreResult<Option<i64>> {
    row.try_get::<Option<i64>, _>(column)
        .map_err(|e| StoreError::InvalidData(column.to_owned(), e.to_string()))
}

fn opt_uuid(row: &sqlx::any::AnyRow, column: &str) -> StoreResult<Option<Uuid>> {
    match opt_text(row, column)? {
        Some(value) => Ok(Some(parse_uuid(column, &value)?)),
        None => Ok(None),
    }
}

fn opt_time(row: &sqlx::any::AnyRow, column: &str) -> StoreResult<Option<OffsetDateTime>> {
    match opt_text(row, column)? {
        Some(value) => Ok(Some(parse_time(column, &value)?)),
        None => Ok(None),
    }
}

fn json_text(row: &sqlx::any::AnyRow, column: &str) -> StoreResult<Value> {
    let raw = text(row, column)?;
    serde_json::from_str(&raw)
        .map_err(|e| StoreError::InvalidJson(column.to_owned(), e.to_string()))
}

fn opt_json(row: &sqlx::any::AnyRow, column: &str) -> StoreResult<Option<Value>> {
    match opt_text(row, column)? {
        Some(raw) => serde_json::from_str(&raw)
            .map(Some)
            .map_err(|e| StoreError::InvalidJson(column.to_owned(), e.to_string())),
        None => Ok(None),
    }
}

fn status<T>(what: &str, value: &str) -> StoreResult<T>
where
    T: FromStr,
    T::Err: std::fmt::Display,
{
    T::from_str(value).map_err(|e| StoreError::InvalidData(what.to_owned(), e.to_string()))
}

/// The Phase-1 store. Clone-cheap (pool handle inside).
#[derive(Clone)]
pub struct Store {
    pool: AnyPool,
    /// True when the URL named SQLite (embedded dev mode).
    pub sqlite: bool,
}

impl Store {
    /// Connect and apply pending migrations. `url` may be a `sqlite://`
    /// path (created if missing) or `postgres://…`. Refuses nothing else:
    /// unknown schemes fail with the driver error, never a silent fallback.
    fn pool_options(max_connections: u32) -> sqlx::any::AnyPoolOptions {
        sqlx::any::AnyPoolOptions::new()
            .max_connections(max_connections)
            .after_connect(|conn, _opts| {
                Box::pin(async move {
                    // SQLite-only pragmas; ignored on Postgres where they
                    // are syntax errors. FK enforcement must be ON per
                    // connection or the DDL's REFERENCES are dead code.
                    let _ = conn.execute("PRAGMA foreign_keys=ON").await;
                    let _ = conn.execute("PRAGMA busy_timeout=5000").await;
                    let _ = conn.execute("PRAGMA journal_mode=WAL").await;
                    Ok(())
                })
            })
    }

    pub async fn connect(url: &str) -> StoreResult<Self> {
        // sqlx AnyPool needs driver registration once per process.
        sqlx::any::install_default_drivers();
        let sqlite = url.starts_with("sqlite:");
        let pool = Self::pool_options(if sqlite { 4 } else { 16 })
            .connect(url)
            .await?;
        let store = Self { pool, sqlite };
        store.migrate().await?;
        Ok(store)
    }

    /// In-memory SQLite store for tests (single connection keeps the
    /// database alive for the pool's lifetime).
    pub async fn connect_memory() -> StoreResult<Self> {
        sqlx::any::install_default_drivers();
        let pool = Self::pool_options(1).connect("sqlite::memory:").await?;
        let store = Self { pool, sqlite: true };
        store.migrate().await?;
        Ok(store)
    }

    /// Apply the embedded migration set once (idempotent DDL + ledger).
    pub async fn migrate(&self) -> StoreResult<()> {
        self.pool
            .execute(
                "CREATE TABLE IF NOT EXISTS schema_migrations (version TEXT PRIMARY KEY, applied_at TEXT NOT NULL)",
            )
            .await?;
        for (version, sql) in MIGRATIONS {
            let applied: Option<String> =
                sqlx::query_scalar("SELECT version FROM schema_migrations WHERE version = ?")
                    .bind(version)
                    .fetch_optional(&self.pool)
                    .await?;
            if applied.is_some() {
                continue;
            }
            // One transaction per migration: the DDL batch and its ledger
            // row commit together or not at all, so a crash mid-migration
            // can never leave half-applied schema behind a recorded
            // version (or applied schema with no ledger row).
            let mut tx = self.pool.begin().await?;
            (&mut *tx).execute(*sql).await?;
            sqlx::query("INSERT INTO schema_migrations (version, applied_at) VALUES (?, ?)")
                .bind(version)
                .bind(fmt_time(now()))
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        }
        Ok(())
    }

    pub fn pool(&self) -> &AnyPool {
        &self.pool
    }

    /// Same-company guard for an optional FK reference: when present, the
    /// referenced row must exist and belong to `company_id`. A missing or
    /// cross-company reference is a Conflict (never a raw FK Database
    /// error leaking SQL to the API layer).
    async fn validate_same_company_ref(
        &self,
        table: &str,
        label: &str,
        id: Option<Uuid>,
        company_id: Uuid,
    ) -> StoreResult<()> {
        let Some(id) = id else { return Ok(()) };
        // Literal SQL per table (table is an internal constant at every
        // call site, never user input); sqlx rejects dynamic SQL strings.
        let row = match table {
            "projects" => {
                sqlx::query("SELECT company_id FROM projects WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
            "goals" => {
                sqlx::query("SELECT company_id FROM goals WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
            "issues" => {
                sqlx::query("SELECT company_id FROM issues WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
            "agents" => {
                sqlx::query("SELECT company_id FROM agents WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
            "heartbeat_runs" => {
                sqlx::query("SELECT company_id FROM heartbeat_runs WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
            other => {
                return Err(StoreError::InvalidData(
                    "table".to_owned(),
                    other.to_owned(),
                ));
            }
        };
        let conflict = || {
            StoreError::Conflict(format!(
                "referenced {label} {id} belongs to another company or does not exist"
            ))
        };
        let Some(row) = row else {
            return Err(conflict());
        };
        let owner = parse_uuid("company_id", &text(&row, "company_id")?)?;
        if owner != company_id {
            Err(conflict())
        } else {
            Ok(())
        }
    }
}

/// Map a constraint violation on insert to Conflict; anything else stays
/// a Database error for operator logs.
/// Map an environments unique violation to the pinned Conflict
/// message: the partial local index (migration 0017) names
/// itself in the driver message on both engines, everything
/// else unique is the name column.
fn environment_unique_conflict(e: sqlx::Error) -> StoreError {
    match e {
        sqlx::Error::Database(ref d) if d.is_unique_violation() => {
            if d.message().contains("local") {
                StoreError::Conflict(
                    "A local environment already exists for this instance.".to_owned(),
                )
            } else {
                StoreError::Conflict("an environment with this name already exists".to_owned())
            }
        }
        other => StoreError::Database(other),
    }
}

fn constraint_conflict(e: sqlx::Error, message: String) -> StoreError {
    match e {
        sqlx::Error::Database(ref d)
            if d.is_unique_violation()
                || d.is_foreign_key_violation()
                || d.is_check_violation() =>
        {
            StoreError::Conflict(message)
        }
        other => StoreError::Database(other),
    }
}

/// Fields for a new issue. The identifier is allocated from the company
/// counter by the store; callers never choose numbers.
pub struct NewIssue {
    pub project_id: Option<Uuid>,
    pub goal_id: Option<Uuid>,
    pub parent_id: Option<Uuid>,
    pub title: String,
    pub description: Option<String>,
    pub priority: IssuePriority,
    pub assignee_agent_id: Option<Uuid>,
    pub assignee_user_id: Option<String>,
}

fn company_from(row: &sqlx::any::AnyRow) -> StoreResult<Company> {
    Ok(Company {
        id: parse_uuid("id", &text(row, "id")?)?,
        name: text(row, "name")?,
        description: opt_text(row, "description")?,
        status: status("status", &text(row, "status")?)?,
        issue_prefix: text(row, "issue_prefix")?,
        issue_counter: int(row, "issue_counter")?,
        budget_monthly_cents: int(row, "budget_monthly_cents")?,
        spent_sub_cents: int(row, "spent_sub_cents")?,
        require_board_approval_for_new_agents: int(row, "require_board_approval_for_new_agents")?
            != 0,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

fn agent_from(row: &sqlx::any::AnyRow) -> StoreResult<Agent> {
    Ok(Agent {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        name: text(row, "name")?,
        role: status("role", &text(row, "role")?)?,
        title: opt_text(row, "title")?,
        status: status("status", &text(row, "status")?)?,
        reports_to: opt_uuid(row, "reports_to")?,
        capabilities: opt_text(row, "capabilities")?,
        adapter_type: AdapterType::new(text(row, "adapter_type")?)
            .map_err(|e| StoreError::InvalidData("adapter_type".into(), e.to_string()))?,
        adapter_config: json_text(row, "adapter_config")?,
        runtime_config: json_text(row, "runtime_config")?,
        default_environment_id: opt_uuid(row, "default_environment_id")?,
        budget_monthly_cents: int(row, "budget_monthly_cents")?,
        spent_sub_cents: int(row, "spent_sub_cents")?,
        last_heartbeat_at: opt_time(row, "last_heartbeat_at")?,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

fn goal_from(row: &sqlx::any::AnyRow) -> StoreResult<Goal> {
    Ok(Goal {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        title: text(row, "title")?,
        description: opt_text(row, "description")?,
        level: status("level", &text(row, "level")?)?,
        status: status("status", &text(row, "status")?)?,
        parent_id: opt_uuid(row, "parent_id")?,
        owner_agent_id: opt_uuid(row, "owner_agent_id")?,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

fn project_from(row: &sqlx::any::AnyRow) -> StoreResult<Project> {
    Ok(Project {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        goal_id: opt_uuid(row, "goal_id")?,
        name: text(row, "name")?,
        description: opt_text(row, "description")?,
        status: status("status", &text(row, "status")?)?,
        lead_agent_id: opt_uuid(row, "lead_agent_id")?,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

fn issue_from(row: &sqlx::any::AnyRow) -> StoreResult<Issue> {
    Ok(Issue {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        project_id: opt_uuid(row, "project_id")?,
        goal_id: opt_uuid(row, "goal_id")?,
        parent_id: opt_uuid(row, "parent_id")?,
        title: text(row, "title")?,
        description: opt_text(row, "description")?,
        status: status("status", &text(row, "status")?)?,
        priority: status("priority", &text(row, "priority")?)?,
        assignee_agent_id: opt_uuid(row, "assignee_agent_id")?,
        assignee_user_id: opt_text(row, "assignee_user_id")?,
        checkout_run_id: opt_uuid(row, "checkout_run_id")?,
        execution_run_id: opt_uuid(row, "execution_run_id")?,
        identifier: opt_text(row, "identifier")?,
        issue_number: opt_int(row, "issue_number")?,
        started_at: opt_time(row, "started_at")?,
        completed_at: opt_time(row, "completed_at")?,
        cancelled_at: opt_time(row, "cancelled_at")?,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

fn approval_from(row: &sqlx::any::AnyRow) -> StoreResult<Approval> {
    Ok(Approval {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        approval_type: status("type", &text(row, "type")?)?,
        status: status("status", &text(row, "status")?)?,
        requested_by_agent_id: opt_uuid(row, "requested_by_agent_id")?,
        decided_by_user_id: opt_text(row, "decided_by_user_id")?,
        decided_at: opt_time(row, "decided_at")?,
        payload: json_text(row, "payload")?,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

impl Store {
    // -- companies -------------------------------------------------------

    pub async fn create_company(&self, name: &str, issue_prefix: &str) -> StoreResult<Company> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO companies (id, name, issue_prefix, created_at, updated_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(name)
        .bind(issue_prefix)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(ref d) if d.is_unique_violation() => {
                StoreError::Conflict(format!("issue prefix {issue_prefix} already exists"))
            }
            other => StoreError::Database(other),
        })?;
        self.get_company(id).await
    }

    pub async fn get_company(&self, id: Uuid) -> StoreResult<Company> {
        let row = sqlx::query("SELECT * FROM companies WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("company {id}")))?;
        company_from(&row)
    }

    pub async fn list_companies(&self) -> StoreResult<Vec<Company>> {
        let rows = sqlx::query("SELECT * FROM companies ORDER BY created_at, id")
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(company_from).collect()
    }

    /// Allocate the next per-company issue number. One UPDATE … RETURNING;
    /// self-correcting against max(issue_number) like upstream.
    pub async fn allocate_issue_number(&self, company_id: Uuid) -> StoreResult<i64> {
        let row = sqlx::query(
            "UPDATE companies SET issue_counter = CASE \
               WHEN issue_counter >= (SELECT COALESCE(MAX(issue_number), 0) FROM issues WHERE company_id = companies.id) \
               THEN issue_counter + 1 \
               ELSE (SELECT COALESCE(MAX(issue_number), 0) + 1 FROM issues WHERE company_id = companies.id) \
             END, updated_at = ? WHERE id = ? RETURNING issue_counter",
        )
        .bind(fmt_time(now()))
        .bind(company_id.to_string())
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("company {company_id}")))?;
        int(&row, "issue_counter")
    }

    /// Add spend to the company rollup counters (exact integer sub-cents).
    pub async fn add_company_spend(&self, company_id: Uuid, sub_cents: i64) -> StoreResult<()> {
        sqlx::query(
            "UPDATE companies SET spent_sub_cents = spent_sub_cents + ?, updated_at = ? WHERE id = ?",
        )
        .bind(sub_cents)
        .bind(fmt_time(now()))
        .bind(company_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // -- agents ----------------------------------------------------------

    pub async fn create_agent(
        &self,
        company_id: Uuid,
        name: &str,
        role: AgentRole,
        adapter_type: &AdapterType,
        adapter_config: &Value,
        created_by_user_id: Option<&str>,
        pending_approval: bool,
    ) -> StoreResult<Agent> {
        let id = new_id();
        let stamp = fmt_time(now());
        let status = if pending_approval {
            AgentStatus::PendingApproval
        } else {
            AgentStatus::Idle
        };
        sqlx::query(
            "INSERT INTO agents (id, company_id, name, role, status, adapter_type, adapter_config, created_by_user_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(name)
        .bind(role.as_str())
        .bind(status.as_str())
        .bind(adapter_type.as_str())
        .bind(adapter_config.to_string())
        .bind(created_by_user_id)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        self.get_agent(id).await
    }

    pub async fn get_agent(&self, id: Uuid) -> StoreResult<Agent> {
        let row = sqlx::query("SELECT * FROM agents WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("agent {id}")))?;
        agent_from(&row)
    }

    pub async fn list_agents(&self, company_id: Uuid) -> StoreResult<Vec<Agent>> {
        let rows = sqlx::query("SELECT * FROM agents WHERE company_id = ? ORDER BY created_at, id")
            .bind(company_id.to_string())
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(agent_from).collect()
    }

    pub async fn set_agent_status(&self, agent_id: Uuid, status: AgentStatus) -> StoreResult<()> {
        sqlx::query("UPDATE agents SET status = ?, updated_at = ? WHERE id = ?")
            .bind(status.as_str())
            .bind(fmt_time(now()))
            .bind(agent_id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn add_agent_spend(&self, agent_id: Uuid, sub_cents: i64) -> StoreResult<()> {
        sqlx::query(
            "UPDATE agents SET spent_sub_cents = spent_sub_cents + ?, updated_at = ? WHERE id = ?",
        )
        .bind(sub_cents)
        .bind(fmt_time(now()))
        .bind(agent_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // -- goals & projects --------------------------------------------------

    pub async fn create_goal(
        &self,
        company_id: Uuid,
        title: &str,
        level: GoalLevel,
        parent_id: Option<Uuid>,
        owner_agent_id: Option<Uuid>,
    ) -> StoreResult<Goal> {
        self.validate_same_company_ref("goals", "parent goal", parent_id, company_id)
            .await?;
        self.validate_same_company_ref("agents", "agent", owner_agent_id, company_id)
            .await?;
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO goals (id, company_id, title, level, parent_id, owner_agent_id, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(title)
        .bind(level.as_str())
        .bind(parent_id.map(|u| u.to_string()))
        .bind(owner_agent_id.map(|u| u.to_string()))
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                "referenced parent goal or agent belongs to another company or does not exist"
                    .to_owned(),
            )
        })?;
        self.get_goal(id).await
    }

    pub async fn list_goals(&self, company_id: Uuid) -> StoreResult<Vec<Goal>> {
        let rows = sqlx::query("SELECT * FROM goals WHERE company_id = ? ORDER BY created_at, id")
            .bind(company_id.to_string())
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(goal_from).collect()
    }

    pub async fn get_goal(&self, id: Uuid) -> StoreResult<Goal> {
        let row = sqlx::query("SELECT * FROM goals WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("goal {id}")))?;
        goal_from(&row)
    }

    pub async fn create_project(
        &self,
        company_id: Uuid,
        goal_id: Option<Uuid>,
        name: &str,
        lead_agent_id: Option<Uuid>,
    ) -> StoreResult<Project> {
        self.validate_same_company_ref("goals", "goal", goal_id, company_id)
            .await?;
        self.validate_same_company_ref("agents", "agent", lead_agent_id, company_id)
            .await?;
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO projects (id, company_id, goal_id, name, lead_agent_id, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(goal_id.map(|u| u.to_string()))
        .bind(name)
        .bind(lead_agent_id.map(|u| u.to_string()))
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                "referenced goal or agent belongs to another company or does not exist".to_owned(),
            )
        })?;
        self.get_project(id).await
    }

    pub async fn get_project(&self, id: Uuid) -> StoreResult<Project> {
        let row = sqlx::query("SELECT * FROM projects WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("project {id}")))?;
        project_from(&row)
    }

    pub async fn list_projects(&self, company_id: Uuid) -> StoreResult<Vec<Project>> {
        let rows =
            sqlx::query("SELECT * FROM projects WHERE company_id = ? ORDER BY created_at, id")
                .bind(company_id.to_string())
                .fetch_all(&self.pool)
                .await?;
        rows.iter().map(project_from).collect()
    }

    // -- issues ------------------------------------------------------------

    pub async fn create_issue(&self, company_id: Uuid, new: NewIssue) -> StoreResult<Issue> {
        if new.assignee_agent_id.is_some() && new.assignee_user_id.is_some() {
            return Err(StoreError::Conflict(
                "issue can only have one assignee".to_owned(),
            ));
        }
        let company = self.get_company(company_id).await?;
        self.validate_same_company_ref("projects", "project", new.project_id, company_id)
            .await?;
        self.validate_same_company_ref("goals", "goal", new.goal_id, company_id)
            .await?;
        self.validate_same_company_ref("issues", "parent issue", new.parent_id, company_id)
            .await?;
        self.validate_same_company_ref("agents", "agent", new.assignee_agent_id, company_id)
            .await?;
        // Allocate + insert with one retry: a concurrent allocator can
        // take the same number first; the identifier unique is the arbiter.
        for _attempt in 0..3 {
            let number = self.allocate_issue_number(company_id).await?;
            let identifier = format_issue_identifier(&company.issue_prefix, number)
                .map_err(|e| StoreError::InvalidData("issue_prefix".to_owned(), e.to_string()))?;
            let id = new_id();
            let stamp = fmt_time(now());
            match sqlx::query(
                "INSERT INTO issues (id, company_id, project_id, goal_id, parent_id, title, description, \
                 priority, assignee_agent_id, assignee_user_id, issue_number, identifier, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(id.to_string())
            .bind(company_id.to_string())
            .bind(new.project_id.map(|u| u.to_string()))
            .bind(new.goal_id.map(|u| u.to_string()))
            .bind(new.parent_id.map(|u| u.to_string()))
            .bind(&new.title)
            .bind(new.description.clone())
            .bind(new.priority.as_str())
            .bind(new.assignee_agent_id.map(|u| u.to_string()))
            .bind(new.assignee_user_id.clone())
            .bind(number)
            .bind(&identifier)
            .bind(&stamp)
            .bind(&stamp)
            .execute(&self.pool)
            .await
            {
                Ok(_) => return self.get_issue(id).await,
                Err(sqlx::Error::Database(ref d)) if d.is_unique_violation() => continue,
                Err(sqlx::Error::Database(ref d))
                    if d.is_foreign_key_violation() || d.is_check_violation() =>
                {
                    return Err(StoreError::Conflict(
                        "referenced project, goal, parent issue or agent belongs to another company or does not exist"
                            .to_owned(),
                    ));
                }
                Err(e) => return Err(StoreError::Database(e)),
            }
        }
        Err(StoreError::Conflict(
            "issue identifier allocation contention".to_owned(),
        ))
    }

    pub async fn get_issue(&self, id: Uuid) -> StoreResult<Issue> {
        let row = sqlx::query("SELECT * FROM issues WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("issue {id}")))?;
        issue_from(&row)
    }

    /// Resolve by UUID or human identifier (`PAP-12`).
    pub async fn get_issue_by_ref(&self, reference: &str) -> StoreResult<Issue> {
        if let Ok(uuid) = Uuid::parse_str(reference) {
            return self.get_issue(uuid).await;
        }
        let row = sqlx::query("SELECT * FROM issues WHERE identifier = ?")
            .bind(reference)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("issue {reference}")))?;
        issue_from(&row)
    }

    pub async fn list_issues(
        &self,
        company_id: Uuid,
        status: Option<IssueStatus>,
        assignee_agent_id: Option<Uuid>,
    ) -> StoreResult<Vec<Issue>> {
        let rows = sqlx::query(
            "SELECT * FROM issues WHERE company_id = ? \
             AND (CAST(? AS TEXT) IS NULL OR status = CAST(? AS TEXT)) \
             AND (CAST(? AS TEXT) IS NULL OR assignee_agent_id = CAST(? AS TEXT)) \
             ORDER BY created_at, id",
        )
        .bind(company_id.to_string())
        .bind(status.map(|s| s.as_str().to_owned()))
        .bind(status.map(|s| s.as_str().to_owned()))
        .bind(assignee_agent_id.map(|u| u.to_string()))
        .bind(assignee_agent_id.map(|u| u.to_string()))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(issue_from).collect()
    }

    /// Atomic checkout: one conditional UPDATE claims the issue for `run_id`.
    /// The run must exist, belong to the same company+agent, and be in a
    /// live status — a fabricated run id can never lock an issue.
    /// Returns the checked-out issue, or Conflict when the predicate fails.
    pub async fn checkout_issue(
        &self,
        issue_id: Uuid,
        agent_id: Uuid,
        run_id: Uuid,
    ) -> StoreResult<Issue> {
        let issue = self.get_issue(issue_id).await?;
        if !issue.may_checkout_by(agent_id) {
            return Err(StoreError::Conflict(format!(
                "issue {issue_id} cannot be checked out by agent {agent_id} now"
            )));
        }
        let run = self.get_run(run_id).await?;
        if run.company_id != issue.company_id
            || run.agent_id != agent_id
            || run.issue_id != Some(issue_id)
            || !matches!(
                run.status,
                HeartbeatRunStatus::Queued
                    | HeartbeatRunStatus::Running
                    | HeartbeatRunStatus::ScheduledRetry
            )
        {
            return Err(StoreError::Conflict(format!(
                "run {run_id} is not a live run for agent {agent_id} and issue {issue_id} in company {}",
                issue.company_id
            )));
        }
        let stamp = fmt_time(now());
        let result = sqlx::query(
            "UPDATE issues SET checkout_run_id = ?, execution_run_id = ?, execution_locked_at = ?, \
             started_at = COALESCE(started_at, ?), updated_at = ? \
             WHERE id = ? AND assignee_agent_id = ? AND assignee_user_id IS NULL \
             AND checkout_run_id IS NULL AND execution_run_id IS NULL \
             AND status IN ('backlog', 'todo', 'blocked', 'in_progress')",
        )
        .bind(run_id.to_string())
        .bind(run_id.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .bind(&stamp)
        .bind(issue_id.to_string())
        .bind(agent_id.to_string())
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(StoreError::Conflict(format!(
                "issue {issue_id} was claimed concurrently"
            )));
        }
        self.get_issue(issue_id).await
    }

    pub async fn release_issue(&self, issue_id: Uuid, run_id: Uuid) -> StoreResult<()> {
        let result = sqlx::query(
            "UPDATE issues SET checkout_run_id = NULL, execution_run_id = NULL, \
             execution_locked_at = NULL, updated_at = ? \
             WHERE id = ? AND (checkout_run_id = ? OR execution_run_id = ?)",
        )
        .bind(fmt_time(now()))
        .bind(issue_id.to_string())
        .bind(run_id.to_string())
        .bind(run_id.to_string())
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(StoreError::Conflict(format!(
                "issue {issue_id} not locked by this run {run_id}"
            )));
        }
        Ok(())
    }

    /// Board override: clear the checkout/execution locks regardless of
    /// holder. NotFound when the issue does not exist.
    pub async fn force_release_issue(&self, issue_id: Uuid) -> StoreResult<()> {
        self.get_issue(issue_id).await?;
        sqlx::query(
            "UPDATE issues SET checkout_run_id = NULL, execution_run_id = NULL, \
             execution_locked_at = NULL, updated_at = ? WHERE id = ?",
        )
        .bind(fmt_time(now()))
        .bind(issue_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn set_issue_status(
        &self,
        issue_id: Uuid,
        status: IssueStatus,
        stamp_field: Option<OffsetDateTime>,
    ) -> StoreResult<Issue> {
        let stamp = fmt_time(now());
        let (completed, cancelled) = match status {
            IssueStatus::Done => (stamp_field.map(fmt_time), None),
            IssueStatus::Cancelled => (None, stamp_field.map(fmt_time)),
            _ => (None, None),
        };
        sqlx::query(
            "UPDATE issues SET status = ?, completed_at = ?, cancelled_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(status.as_str())
        .bind(completed)
        .bind(cancelled)
        .bind(&stamp)
        .bind(issue_id.to_string())
        .execute(&self.pool)
        .await?;
        self.get_issue(issue_id).await
    }

    // -- comments ----------------------------------------------------------

    pub async fn create_comment(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        author_agent_id: Option<Uuid>,
        author_user_id: Option<&str>,
        created_by_run_id: Option<Uuid>,
        body: &str,
        client_request_id: Option<&str>,
    ) -> StoreResult<uuid::Uuid> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO issue_comments (id, company_id, issue_id, author_agent_id, author_user_id, \
             created_by_run_id, client_request_id, body, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(author_agent_id.map(|u| u.to_string()))
        .bind(author_user_id)
        .bind(created_by_run_id.map(|u| u.to_string()))
        .bind(client_request_id)
        .bind(body)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(ref d) if d.is_unique_violation() => StoreError::Conflict(
                "duplicate client_request_id for this issue/author".to_owned(),
            ),
            other => StoreError::Database(other),
        })?;
        Ok(id)
    }

    pub async fn list_comments(&self, issue_id: Uuid) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id, company_id, issue_id, author_agent_id, author_user_id, body, created_at \
             FROM issue_comments WHERE issue_id = ? AND deleted_at IS NULL ORDER BY created_at, id",
        )
        .bind(issue_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            // Read-half redaction (Phase 8 contract section 9, S7):
            // comments are stored verbatim (`create_comment` does
            // not redact), so the credential walker applies here.
            // Plain bodies pass through unchanged.
            out.push(paperclip_domain::redaction::redact_value(
                &serde_json::json!({
                    "id": text(row, "id")?,
                    "companyId": text(row, "company_id")?,
                    "issueId": text(row, "issue_id")?,
                    "authorAgentId": opt_text(row, "author_agent_id")?,
                    "authorUserId": opt_text(row, "author_user_id")?,
                    "body": text(row, "body")?,
                    "createdAt": text(row, "created_at")?,
                }),
            ));
        }
        Ok(out)
    }

    // -- heartbeat-context sub-reads (Phase 8 contract section 3.6,
    //    S1-E1; read-only, company-bound in SQL where a company is
    //    known) -------------------------------------------------------

    /// One live comment by id, or `None` (absent or deleted). The
    /// caller applies the issue-match guard (contract section 3.2).
    /// Defense in depth (Phase 8 review LOW): the SQL also requires
    /// the comment's company to equal its issue's company, so a
    /// corrupt cross-company comment row never surfaces at all.
    pub async fn get_issue_comment(&self, comment_id: Uuid) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT id, company_id, issue_id, author_agent_id, author_user_id, body, created_at \
             FROM issue_comments WHERE id = ? AND deleted_at IS NULL \
             AND EXISTS (SELECT 1 FROM issues \
                         WHERE issues.id = issue_comments.issue_id \
                         AND issues.company_id = issue_comments.company_id)",
        )
        .bind(comment_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(paperclip_domain::redaction::redact_value(
                &serde_json::json!({
                    "id": text(&row, "id")?,
                    "companyId": text(&row, "company_id")?,
                    "issueId": text(&row, "issue_id")?,
                    "authorAgentId": opt_text(&row, "author_agent_id")?,
                    "authorUserId": opt_text(&row, "author_user_id")?,
                    "body": text(&row, "body")?,
                    "createdAt": text(&row, "created_at")?,
                }),
            ))),
            None => Ok(None),
        }
    }

    /// `{totalComments, latestCommentId, latestCommentAt}` over live
    /// comments (`deleted_at IS NULL`); latest is newest
    /// `(created_at, id)`. Empty issue: 0 / null / null.
    pub async fn get_comment_cursor(&self, issue_id: Uuid) -> StoreResult<Value> {
        let issue = issue_id.to_string();
        let total_row = sqlx::query(
            "SELECT COUNT(*) AS total FROM issue_comments \
             WHERE issue_id = ? AND deleted_at IS NULL",
        )
        .bind(&issue)
        .fetch_one(&self.pool)
        .await?;
        let latest = sqlx::query(
            "SELECT id, created_at FROM issue_comments \
             WHERE issue_id = ? AND deleted_at IS NULL \
             ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(&issue)
        .fetch_optional(&self.pool)
        .await?;
        Ok(serde_json::json!({
            "totalComments": int(&total_row, "total")?,
            "latestCommentId": match &latest {
                Some(row) => Value::String(text(row, "id")?),
                None => Value::Null,
            },
            "latestCommentAt": match &latest {
                Some(row) => Value::String(text(row, "created_at")?),
                None => Value::Null,
            },
        }))
    }

    /// Ancestor chain root-first (`{id, identifier, title, status,
    /// priority}` per node), excluding the issue itself. The CTE
    /// walks `parent_id` (depth-bounded at 50) and stops at a
    /// company change, so a cross-company parent is suppressed —
    /// never leaked (contract section 3.2 authz gates).
    pub async fn list_issue_ancestors(&self, issue_id: Uuid) -> StoreResult<Vec<Value>> {
        let issue = issue_id.to_string();
        let rows = sqlx::query(
            "WITH RECURSIVE anc AS ( \
                 SELECT i.id, i.company_id, i.parent_id, i.identifier, i.title, \
                        i.status, i.priority, 0 AS depth \
                 FROM issues i WHERE i.id = ? \
                 UNION ALL \
                 SELECT p.id, p.company_id, p.parent_id, p.identifier, p.title, \
                        p.status, p.priority, anc.depth + 1 \
                 FROM anc JOIN issues p ON p.id = anc.parent_id \
                 WHERE p.company_id = anc.company_id AND anc.depth < 50 \
             ) \
             SELECT id, identifier, title, status, priority FROM anc \
             WHERE depth > 0 AND id != ? ORDER BY depth DESC, id ASC",
        )
        .bind(&issue)
        .bind(&issue)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(serde_json::json!({
                "id": text(row, "id")?,
                "identifier": opt_text(row, "identifier")?,
                "title": text(row, "title")?,
                "status": text(row, "status")?,
                "priority": text(row, "priority")?,
            }));
        }
        Ok(out)
    }

    /// `{blockedBy, blocks}` relation summaries. `blocks` edges
    /// only: blockedBy names issues whose `blocks` edge points at
    /// this issue; blocks names issues this issue's edges point
    /// at. Relation company and related-issue company must both
    /// equal this issue's company in SQL — cross-company nodes are
    /// suppressed (no existence leak). A missing issue reads as
    /// two empty lists; the caller loads the issue first (404).
    pub async fn get_issue_relation_summaries(&self, issue_id: Uuid) -> StoreResult<Value> {
        let issue = issue_id.to_string();
        let summarize = |row: &sqlx::any::AnyRow| -> StoreResult<Value> {
            Ok(serde_json::json!({
                "id": text(row, "id")?,
                "identifier": opt_text(row, "identifier")?,
                "title": text(row, "title")?,
                "status": text(row, "status")?,
                "priority": text(row, "priority")?,
                "assigneeAgentId": opt_text(row, "assignee_agent_id")?,
                "assigneeUserId": opt_text(row, "assignee_user_id")?,
            }))
        };
        let blocked_rows = sqlx::query(
            "SELECT i.id, i.identifier, i.title, i.status, i.priority, \
                    i.assignee_agent_id, i.assignee_user_id \
             FROM issue_relations r JOIN issues i ON i.id = r.issue_id \
             WHERE r.type = 'blocks' AND r.related_issue_id = ? \
               AND r.company_id = (SELECT company_id FROM issues WHERE id = ?) \
               AND i.company_id = r.company_id \
             ORDER BY i.title ASC, i.id ASC",
        )
        .bind(&issue)
        .bind(&issue)
        .fetch_all(&self.pool)
        .await?;
        let blocking_rows = sqlx::query(
            "SELECT i.id, i.identifier, i.title, i.status, i.priority, \
                    i.assignee_agent_id, i.assignee_user_id \
             FROM issue_relations r JOIN issues i ON i.id = r.related_issue_id \
             WHERE r.type = 'blocks' AND r.issue_id = ? \
               AND r.company_id = (SELECT company_id FROM issues WHERE id = ?) \
               AND i.company_id = r.company_id \
             ORDER BY i.title ASC, i.id ASC",
        )
        .bind(&issue)
        .bind(&issue)
        .fetch_all(&self.pool)
        .await?;
        let mut blocked_by = Vec::with_capacity(blocked_rows.len());
        for row in &blocked_rows {
            blocked_by.push(summarize(row)?);
        }
        let mut blocks = Vec::with_capacity(blocking_rows.len());
        for row in &blocking_rows {
            blocks.push(summarize(row)?);
        }
        Ok(serde_json::json!({ "blockedBy": blocked_by, "blocks": blocks }))
    }

    /// Latest document for `(issue, key)`:
    /// `{key, title, body, latestRevisionId, latestRevisionNumber,
    /// updatedAt}` or `None`. Body is `documents.latest_body`.
    pub async fn get_issue_document_by_key(
        &self,
        issue_id: Uuid,
        key: &str,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT idoc.key AS doc_key, d.title, d.latest_body, \
                    d.latest_revision_id, d.latest_revision_number, d.updated_at \
             FROM issue_documents idoc \
             JOIN documents d ON d.id = idoc.document_id \
             WHERE idoc.issue_id = ? AND idoc.key = ?",
        )
        .bind(issue_id.to_string())
        .bind(key)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(serde_json::json!({
                "key": text(&row, "doc_key")?,
                "title": opt_text(&row, "title")?,
                "body": text(&row, "latest_body")?,
                "latestRevisionId": opt_text(&row, "latest_revision_id")?,
                "latestRevisionNumber": int(&row, "latest_revision_number")?,
                "updatedAt": text(&row, "updated_at")?,
            }))),
            None => Ok(None),
        }
    }

    /// Earliest goal in the company (`created_at ASC, id ASC`), or
    /// `None`. Pinned Rust definition (contract section 3.6): the
    /// upstream `getDefaultCompanyGoal` body was not opened, so
    /// this op's body is the definition; signature is normative.
    pub async fn get_default_company_goal(&self, company_id: Uuid) -> StoreResult<Option<Goal>> {
        let row = sqlx::query(
            "SELECT * FROM goals WHERE company_id = ? \
             ORDER BY created_at ASC, id ASC LIMIT 1",
        )
        .bind(company_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(goal_from(&row)?)),
            None => Ok(None),
        }
    }

    // -- approvals ---------------------------------------------------------

    pub async fn create_approval(
        &self,
        company_id: Uuid,
        approval_type: ApprovalType,
        requested_by_agent_id: Option<Uuid>,
        requested_by_user_id: Option<&str>,
        payload: &Value,
    ) -> StoreResult<Approval> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO approvals (id, company_id, type, requested_by_agent_id, requested_by_user_id, payload, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(approval_type.as_str())
        .bind(requested_by_agent_id.map(|u| u.to_string()))
        .bind(requested_by_user_id)
        .bind(payload.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        self.get_approval(id).await
    }

    pub async fn get_approval(&self, id: Uuid) -> StoreResult<Approval> {
        let row = sqlx::query("SELECT * FROM approvals WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("approval {id}")))?;
        Ok(Approval {
            id: parse_uuid("id", &text(&row, "id")?)?,
            company_id: parse_uuid("company_id", &text(&row, "company_id")?)?,
            approval_type: status("type", &text(&row, "type")?)?,
            status: status("status", &text(&row, "status")?)?,
            requested_by_agent_id: opt_uuid(&row, "requested_by_agent_id")?,
            decided_by_user_id: opt_text(&row, "decided_by_user_id")?,
            decided_at: opt_time(&row, "decided_at")?,
            payload: json_text(&row, "payload")?,
            created_at: parse_time("created_at", &text(&row, "created_at")?)?,
            updated_at: parse_time("updated_at", &text(&row, "updated_at")?)?,
        })
    }

    pub async fn list_approvals(
        &self,
        company_id: Uuid,
        status_filter: Option<ApprovalStatus>,
    ) -> StoreResult<Vec<Approval>> {
        let rows = sqlx::query(
            "SELECT * FROM approvals WHERE company_id = ? AND (CAST(? AS TEXT) IS NULL OR status = CAST(? AS TEXT)) ORDER BY created_at, id",
        )
        .bind(company_id.to_string())
        .bind(status_filter.map(|s| s.as_str().to_owned()))
        .bind(status_filter.map(|s| s.as_str().to_owned()))
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(Approval {
                id: parse_uuid("id", &text(row, "id")?)?,
                company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
                approval_type: status("type", &text(row, "type")?)?,
                status: status("status", &text(row, "status")?)?,
                requested_by_agent_id: opt_uuid(row, "requested_by_agent_id")?,
                decided_by_user_id: opt_text(row, "decided_by_user_id")?,
                decided_at: opt_time(row, "decided_at")?,
                payload: json_text(row, "payload")?,
                created_at: parse_time("created_at", &text(row, "created_at")?)?,
                updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
            });
        }
        Ok(out)
    }

    /// CAS decide: only pending/revision_requested may transition.
    pub async fn decide_approval(
        &self,
        id: Uuid,
        decision: ApprovalStatus,
        decided_by_user_id: &str,
        note: Option<&str>,
    ) -> StoreResult<Approval> {
        let stamp = fmt_time(now());
        let result = sqlx::query(
            "UPDATE approvals SET status = ?, decided_by_user_id = ?, decided_at = ?, \
             decision_note = ?, updated_at = ? \
             WHERE id = ? AND status IN ('pending', 'revision_requested')",
        )
        .bind(decision.as_str())
        .bind(decided_by_user_id)
        .bind(&stamp)
        .bind(note)
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            // Distinguish missing (404) from already-decided (409).
            match self.get_approval(id).await {
                Ok(_) => {
                    return Err(StoreError::Conflict(format!(
                        "approval {id} is not decidable in its current status"
                    )));
                }
                Err(e) => return Err(e),
            }
        }
        self.get_approval(id).await
    }

    // -- approval links & comments (Phase 7 contract section 6.1) ---------
    //
    // The eleven pinned Lane D ops (Phase 6 section 5.1 signatures as
    // repeated in Phase 7 section 6.1; domain `Approval`/`Issue`
    // returns, `author_user_id: Option<String>` deviation for the
    // TEXT sentinel column). Link runs in one tx: both parents load,
    // triple same-company else `NotFound`, idempotent insert.

    /// Parsed `agents.permissions` JSON. The domain `Agent` does not
    /// project the column; the approval-link gate (Phase 7 section
    /// 6.2) reads `canCreateAgents` through here.
    pub async fn get_agent_permissions(&self, id: Uuid) -> StoreResult<Value> {
        let row = sqlx::query("SELECT permissions FROM agents WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("agent {id}")))?;
        json_text(&row, "permissions")
    }

    pub async fn link_issue_approval(
        &self,
        issue_id: Uuid,
        approval_id: Uuid,
        company_id: Uuid,
        created_by_agent_id: Option<Uuid>,
        created_by_user_id: Option<String>,
    ) -> StoreResult<()> {
        let stamp = fmt_time(now());
        let mut tx = self.pool.begin().await?;
        let issue_company =
            sqlx::query_scalar::<_, String>("SELECT company_id FROM issues WHERE id = ?")
                .bind(issue_id.to_string())
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| StoreError::NotFound(format!("issue {issue_id}")))?;
        let approval_company =
            sqlx::query_scalar::<_, String>("SELECT company_id FROM approvals WHERE id = ?")
                .bind(approval_id.to_string())
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| StoreError::NotFound(format!("approval {approval_id}")))?;
        let company_text = company_id.to_string();
        if issue_company != company_text || approval_company != company_text {
            return Err(StoreError::NotFound("resource not found".to_owned()));
        }
        sqlx::query(
            "INSERT INTO issue_approvals \
                 (issue_id, approval_id, company_id, created_by_agent_id, created_by_user_id, created_at) \
             VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT (issue_id, approval_id) DO NOTHING",
        )
        .bind(issue_id.to_string())
        .bind(approval_id.to_string())
        .bind(&company_text)
        .bind(created_by_agent_id.map(|id| id.to_string()))
        .bind(created_by_user_id)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn unlink_issue_approval(
        &self,
        issue_id: Uuid,
        approval_id: Uuid,
    ) -> StoreResult<bool> {
        let result =
            sqlx::query("DELETE FROM issue_approvals WHERE issue_id = ? AND approval_id = ?")
                .bind(issue_id.to_string())
                .bind(approval_id.to_string())
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Approvals linked to an issue, newest link first. The JOIN
    /// requires the link row's company to match both parents'
    /// companies, so a corrupted/hand-seeded cross-company row is
    /// excluded in SQL (replacing the per-row fetch loop).
    pub async fn list_approvals_for_issue(&self, issue_id: Uuid) -> StoreResult<Vec<Approval>> {
        let rows = sqlx::query(
            "SELECT a.* FROM issue_approvals ia \
             JOIN approvals a ON a.id = ia.approval_id \
             JOIN issues i ON i.id = ia.issue_id \
             WHERE ia.issue_id = ? \
               AND ia.company_id = a.company_id \
               AND ia.company_id = i.company_id \
             ORDER BY ia.created_at DESC, ia.approval_id ASC",
        )
        .bind(issue_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(approval_from).collect()
    }

    /// Issues linked to an approval, newest link first (mirror of
    /// `list_approvals_for_issue`).
    pub async fn list_issues_for_approval(&self, approval_id: Uuid) -> StoreResult<Vec<Issue>> {
        let rows = sqlx::query(
            "SELECT i.* FROM issue_approvals ia \
             JOIN issues i ON i.id = ia.issue_id \
             JOIN approvals a ON a.id = ia.approval_id \
             WHERE ia.approval_id = ? \
               AND ia.company_id = i.company_id \
               AND ia.company_id = a.company_id \
             ORDER BY ia.created_at DESC, ia.issue_id ASC",
        )
        .bind(approval_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(issue_from).collect()
    }

    pub async fn list_approval_comments(
        &self,
        approval_id: Uuid,
    ) -> StoreResult<Vec<ApprovalCommentRow>> {
        let rows = sqlx::query(
            "SELECT id, approval_id, author_agent_id, author_user_id, body, created_at \
             FROM approval_comments WHERE approval_id = ? \
             ORDER BY created_at ASC, id ASC",
        )
        .bind(approval_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(approval_comment_from).collect()
    }

    /// Append a comment; the store mints the id and timestamp.
    /// `author_user_id` is TEXT (including the local-board sentinel
    /// `local-board`), not a UUID — see Phase 7 section 6.1.
    pub async fn add_approval_comment(
        &self,
        approval_id: Uuid,
        author_agent_id: Option<Uuid>,
        author_user_id: Option<String>,
        body: &str,
    ) -> StoreResult<ApprovalCommentRow> {
        let exists = sqlx::query_scalar::<_, i64>("SELECT 1 FROM approvals WHERE id = ?")
            .bind(approval_id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        if exists.is_none() {
            return Err(StoreError::NotFound(format!("approval {approval_id}")));
        }
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO approval_comments \
                 (id, approval_id, author_agent_id, author_user_id, body, created_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(approval_id.to_string())
        .bind(author_agent_id.map(|value| value.to_string()))
        .bind(author_user_id.as_deref())
        .bind(body)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        Ok(ApprovalCommentRow {
            id,
            approval_id,
            author_agent_id,
            author_user_id,
            body: body.to_owned(),
            created_at: stamp,
        })
    }

    // -- wakeups, runs, events --------------------------------------------

    /// Enqueue a wakeup and its queued run atomically enough for Phase 1
    /// (two inserts, run second; a crash between leaves a queued wakeup
    /// the dispatcher reconciles — documented, not hidden). Idempotency
    /// key replay returns the existing wakeup's run.
    pub async fn enqueue_wakeup(
        &self,
        company_id: Uuid,
        agent_id: Uuid,
        issue_id: Option<Uuid>,
        source: &str,
        trigger_detail: Option<&str>,
        payload: &Value,
        idempotency_key: Option<&str>,
        requested_by_actor_type: Option<&str>,
        requested_by_actor_id: Option<&str>,
    ) -> StoreResult<HeartbeatRun> {
        self.enqueue_wakeup_inner(
            company_id,
            agent_id,
            issue_id,
            source,
            trigger_detail,
            payload,
            idempotency_key,
            requested_by_actor_type,
            requested_by_actor_id,
            "queued",
        )
        .await
    }

    /// Latest wakeup run for (company, idempotency_key), any status:
    /// replay is by key alone, so a settled run replays as itself.
    async fn wakeup_run_by_key(
        &self,
        company_id: Uuid,
        key: &str,
    ) -> StoreResult<Option<HeartbeatRun>> {
        let existing = sqlx::query(
            "SELECT run_id FROM agent_wakeup_requests WHERE company_id = ? AND idempotency_key = ? ORDER BY requested_at DESC, id DESC LIMIT 1",
        )
        .bind(company_id.to_string())
        .bind(key)
        .fetch_optional(&self.pool)
        .await?;
        match existing {
            Some(row) => match opt_uuid(&row, "run_id")? {
                Some(run_id) => Ok(Some(self.get_run(run_id).await?)),
                None => Ok(None),
            },
            None => Ok(None),
        }
    }

    /// Shared wakeup+run insert path. `initial_run_status` is `queued`
    /// for a dispatchable run, or `scheduled_retry` for a run that must
    /// not be claimed until its holder flips it (enqueue_and_checkout).
    #[allow(clippy::too_many_arguments)]
    async fn enqueue_wakeup_inner(
        &self,
        company_id: Uuid,
        agent_id: Uuid,
        issue_id: Option<Uuid>,
        source: &str,
        trigger_detail: Option<&str>,
        payload: &Value,
        idempotency_key: Option<&str>,
        requested_by_actor_type: Option<&str>,
        requested_by_actor_id: Option<&str>,
        initial_run_status: &'static str,
    ) -> StoreResult<HeartbeatRun> {
        if let Some(key) = idempotency_key
            && let Some(run) = self.wakeup_run_by_key(company_id, key).await?
        {
            return Ok(run);
        }
        if let Some(iid) = issue_id {
            let issue = self.get_issue(iid).await?;
            if issue.company_id != company_id || issue.assignee_agent_id != Some(agent_id) {
                return Err(StoreError::Conflict(format!(
                    "issue {iid} is not assigned to agent {agent_id} in this company"
                )));
            }
        }
        // Per-agent queued-run cap: bounds a runaway enqueue loop before it
        // can flood the dispatcher. Idempotent replays returned above do
        // not count against the cap.
        let queued: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM heartbeat_runs WHERE agent_id = ? AND status = 'queued'",
        )
        .bind(agent_id.to_string())
        .fetch_one(&self.pool)
        .await?;
        if queued >= 100 {
            return Err(StoreError::Conflict(format!(
                "agent wakeup queue full for agent {agent_id}"
            )));
        }
        let wakeup_id = new_id();
        let run_id = new_id();
        let stamp = fmt_time(now());
        let scope_kind = if issue_id.is_some() {
            "issue"
        } else {
            "company"
        };
        let wakeup_insert = sqlx::query(
            "INSERT INTO agent_wakeup_requests (id, company_id, agent_id, source, trigger_detail, payload, status, \
             requested_by_actor_type, requested_by_actor_id, idempotency_key, run_id, requested_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, 'queued', ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(wakeup_id.to_string())
        .bind(company_id.to_string())
        .bind(agent_id.to_string())
        .bind(source)
        .bind(trigger_detail)
        .bind(payload.to_string())
        .bind(requested_by_actor_type)
        .bind(requested_by_actor_id)
        .bind(idempotency_key)
        .bind(run_id.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await;
        match wakeup_insert {
            Ok(_) => {}
            Err(sqlx::Error::Database(ref d)) if d.is_unique_violation() => {
                // Concurrent enqueue with the same key won the insert:
                // replay its run instead of erroring.
                if let Some(key) = idempotency_key
                    && let Some(run) = self.wakeup_run_by_key(company_id, key).await?
                {
                    return Ok(run);
                }
                return Err(StoreError::Conflict(
                    "concurrent enqueue with same idempotency key; retry to replay".to_owned(),
                ));
            }
            Err(e) => return Err(StoreError::Database(e)),
        }
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, invocation_source, \
             trigger_detail, status, wakeup_request_id, context_snapshot, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(run_id.to_string())
        .bind(company_id.to_string())
        .bind(agent_id.to_string())
        .bind(scope_kind)
        .bind(issue_id.map(|u| u.to_string()))
        .bind(source)
        .bind(trigger_detail)
        .bind(initial_run_status)
        .bind(wakeup_id.to_string())
        .bind(payload.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        self.get_run(run_id).await
    }

    /// Enqueue a run bound to `issue_id`, check the issue out for it, and
    /// flip it live — one call for the dispatch hot path. The run starts
    /// `scheduled_retry` (not dispatchable, so no other worker can claim
    /// it before the checkout), then checkout locks the issue, then a
    /// CAS flips `scheduled_retry → running`. On checkout failure the
    /// run is settled Cancelled and the checkout error is returned, so
    /// no live-but-unlocked run leaks. An idempotent replay of a call
    /// that already holds the checkout returns the held (run, issue).
    #[allow(clippy::too_many_arguments)]
    pub async fn enqueue_and_checkout(
        &self,
        company_id: Uuid,
        agent_id: Uuid,
        issue_id: Uuid,
        source: &str,
        trigger_detail: Option<&str>,
        payload: &Value,
        idempotency_key: Option<&str>,
        requested_by_actor_type: Option<&str>,
        requested_by_actor_id: Option<&str>,
    ) -> StoreResult<(HeartbeatRun, Issue)> {
        let run = self
            .enqueue_wakeup_inner(
                company_id,
                agent_id,
                Some(issue_id),
                source,
                trigger_detail,
                payload,
                idempotency_key,
                requested_by_actor_type,
                requested_by_actor_id,
                "scheduled_retry",
            )
            .await?;
        // Idempotent retry: this run already holds the checkout.
        let current = self.get_issue(issue_id).await?;
        if current.checkout_run_id == Some(run.id) && current.execution_run_id == Some(run.id) {
            self.flip_run_to_running(run.id).await?;
            return Ok((self.get_run(run.id).await?, current));
        }
        match self.checkout_issue(issue_id, agent_id, run.id).await {
            Ok(issue) => {
                self.flip_run_to_running(run.id).await?;
                Ok((self.get_run(run.id).await?, issue))
            }
            Err(e) => {
                // Settle the never-started run so it cannot linger as a
                // live scheduled_retry; the checkout error is the result.
                let _ = self
                    .settle_run(
                        run.id,
                        HeartbeatRunStatus::Cancelled,
                        None,
                        None,
                        Some("cancelled because issue checkout failed"),
                        None,
                        None,
                        None,
                        None,
                        None,
                    )
                    .await;
                Err(e)
            }
        }
    }

    /// CAS `scheduled_retry → running` (started_at = now) for a run this
    /// caller just checked an issue out for. A replayed pre-existing
    /// queued run flips from `queued`; an already-running run is left
    /// as-is. Anything else is a Conflict.
    async fn flip_run_to_running(&self, run_id: Uuid) -> StoreResult<()> {
        let stamp = fmt_time(now());
        let flipped = sqlx::query(
            "UPDATE heartbeat_runs SET status = 'running', started_at = ?, updated_at = ? WHERE id = ? AND status = 'scheduled_retry'",
        )
        .bind(&stamp)
        .bind(&stamp)
        .bind(run_id.to_string())
        .execute(&self.pool)
        .await?;
        if flipped.rows_affected() == 1 {
            sqlx::query(
                "UPDATE agent_wakeup_requests SET status = 'claimed', claimed_at = ?, updated_at = ? WHERE run_id = ? AND status = 'queued'",
            )
            .bind(&stamp)
            .bind(&stamp)
            .bind(run_id.to_string())
            .execute(&self.pool)
            .await?;
            return Ok(());
        }
        let cur = self.get_run(run_id).await?;
        match cur.status {
            HeartbeatRunStatus::Running => Ok(()),
            HeartbeatRunStatus::Queued => {
                let flipped = sqlx::query(
                    "UPDATE heartbeat_runs SET status = 'running', started_at = ?, updated_at = ? WHERE id = ? AND status = 'queued'",
                )
                .bind(&stamp)
                .bind(&stamp)
                .bind(run_id.to_string())
                .execute(&self.pool)
                .await?;
                if flipped.rows_affected() == 1 {
                    Ok(())
                } else {
                    Err(StoreError::Conflict(format!(
                        "run {run_id} could not be flipped to running"
                    )))
                }
            }
            other => Err(StoreError::Conflict(format!(
                "run {run_id} in status {other} cannot be flipped to running"
            ))),
        }
    }

    pub async fn get_run(&self, id: Uuid) -> StoreResult<HeartbeatRun> {
        let row = sqlx::query("SELECT * FROM heartbeat_runs WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("heartbeat run {id}")))?;
        run_from(&row)
    }

    pub async fn list_runs(&self, company_id: Uuid, limit: i64) -> StoreResult<Vec<HeartbeatRun>> {
        let rows = sqlx::query(
            "SELECT * FROM heartbeat_runs WHERE company_id = ? ORDER BY created_at DESC, id DESC LIMIT ?",
        )
        .bind(company_id.to_string())
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(run_from).collect()
    }

    /// Claim the oldest queued run for an agent (CAS queued→running).
    /// Losing a CAS race tries the next candidate instead of giving up.
    pub async fn claim_next_run(&self, agent_id: Uuid) -> StoreResult<Option<HeartbeatRun>> {
        for _ in 0..5 {
            let candidate = sqlx::query(
                "SELECT id FROM heartbeat_runs WHERE agent_id = ? AND status = 'queued' ORDER BY created_at, id LIMIT 1",
            )
            .bind(agent_id.to_string())
            .fetch_optional(&self.pool)
            .await?;
            let Some(row) = candidate else {
                return Ok(None);
            };
            let run_id = parse_uuid("id", &text(&row, "id")?)?;
            let stamp = fmt_time(now());
            let claimed = sqlx::query(
                "UPDATE heartbeat_runs SET status = 'running', started_at = ?, updated_at = ? WHERE id = ? AND status = 'queued'",
            )
            .bind(&stamp)
            .bind(&stamp)
            .bind(run_id.to_string())
            .execute(&self.pool)
            .await?;
            if claimed.rows_affected() == 1 {
                sqlx::query(
                    "UPDATE agent_wakeup_requests SET status = 'claimed', claimed_at = ?, updated_at = ? WHERE run_id = ? AND status = 'queued'",
                )
                .bind(&stamp)
                .bind(&stamp)
                .bind(run_id.to_string())
                .execute(&self.pool)
                .await?;
                return Ok(Some(self.get_run(run_id).await?));
            }
        }
        Ok(None)
    }

    pub async fn settle_run(
        &self,
        run_id: Uuid,
        status: HeartbeatRunStatus,
        exit_code: Option<i32>,
        signal: Option<&str>,
        error: Option<&str>,
        usage: Option<&Value>,
        result: Option<&Value>,
        stdout_excerpt: Option<&str>,
        stderr_excerpt: Option<&str>,
        session_after: Option<&str>,
    ) -> StoreResult<HeartbeatRun> {
        let stamp = fmt_time(now());
        let settled = sqlx::query(
            "UPDATE heartbeat_runs SET status = ?, exit_code = COALESCE(?, exit_code), signal = COALESCE(?, signal), error = COALESCE(?, error), \
             usage_json = COALESCE(?, usage_json), result_json = COALESCE(?, result_json), \
             stdout_excerpt = COALESCE(?, stdout_excerpt), stderr_excerpt = COALESCE(?, stderr_excerpt), \
             session_id_after = COALESCE(?, session_id_after), run_token_hash = NULL, run_token_expires_at = NULL, \
             finished_at = ?, updated_at = ? \
             WHERE id = ? AND status IN ('queued', 'running', 'scheduled_retry')",
        )
        .bind(status.as_str())
        .bind(exit_code)
        .bind(signal)
        .bind(error)
        .bind(usage.map(|v| v.to_string()))
        .bind(result.map(|v| v.to_string()))
        .bind(stdout_excerpt)
        .bind(stderr_excerpt)
        .bind(session_after)
        .bind(&stamp)
        .bind(&stamp)
        .bind(run_id.to_string())
        .execute(&self.pool)
        .await?;
        if settled.rows_affected() == 0 {
            // Already terminal (or missing): never resurrect a settled run.
            return match self.get_run(run_id).await {
                Ok(_) => Err(StoreError::Conflict(format!(
                    "run {run_id} is already settled"
                ))),
                Err(e) => Err(e),
            };
        }
        // Terminal settle releases the issue locks this run held.
        sqlx::query(
            "UPDATE issues SET checkout_run_id = NULL, execution_run_id = NULL, execution_locked_at = NULL, updated_at = ? \
             WHERE checkout_run_id = ? OR execution_run_id = ?",
        )
        .bind(&stamp)
        .bind(run_id.to_string())
        .bind(run_id.to_string())
        .execute(&self.pool)
        .await?;
        // Wakeup bookkeeping follows the run terminal state.
        let wake_status = match status {
            HeartbeatRunStatus::Succeeded => "completed",
            HeartbeatRunStatus::Cancelled => "cancelled",
            _ => "failed",
        };
        sqlx::query(
            "UPDATE agent_wakeup_requests SET status = ?, finished_at = ?, error = COALESCE(?, error), updated_at = ? WHERE run_id = ?",
        )
        .bind(wake_status)
        .bind(&stamp)
        .bind(error)
        .bind(&stamp)
        .bind(run_id.to_string())
        .execute(&self.pool)
        .await?;
        self.get_run(run_id).await
    }

    /// Reap runs stuck in `running` since before the cutoff — the
    /// server-restart orphan case, where no live process will ever settle
    /// them. Each is settled as Failed; a run settled concurrently since
    /// the scan (Conflict from `settle_run`) is skipped, not an error.
    /// Returns how many runs were reaped.
    pub async fn reap_stuck_runs(&self, older_than_seconds: i64) -> StoreResult<u64> {
        let cutoff = fmt_time(now() - time::Duration::seconds(older_than_seconds));
        let rows = sqlx::query(
            "SELECT id FROM heartbeat_runs WHERE status = 'running' AND started_at IS NOT NULL AND started_at < ? ORDER BY started_at, id",
        )
        .bind(&cutoff)
        .fetch_all(&self.pool)
        .await?;
        let mut reaped: u64 = 0;
        for row in &rows {
            let run_id = parse_uuid("id", &text(row, "id")?)?;
            match self
                .settle_run(
                    run_id,
                    HeartbeatRunStatus::Failed,
                    None,
                    None,
                    Some("orphaned: server restarted during run"),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
            {
                Ok(_) => reaped += 1,
                Err(StoreError::Conflict(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(reaped)
    }

    /// Append a run event; seq is per-run monotonic via MAX(seq)+1 inside
    /// the caller's serialized settle path (Phase-1 runs settle serially).
    /// Message is truncated to 8192 chars and payload to 65536 chars.
    /// Events past seq 10000 are dropped (seq still advances and is
    /// returned) so a chatty run cannot grow the events table unbounded.
    pub async fn append_run_event(
        &self,
        run_id: Uuid,
        event_type: &str,
        stream: Option<&str>,
        level: Option<&str>,
        message: Option<&str>,
        payload: Option<&Value>,
    ) -> StoreResult<i64> {
        let run = self.get_run(run_id).await?;
        let seq_row = sqlx::query(
            "UPDATE heartbeat_runs SET next_event_seq = next_event_seq + 1, updated_at = ? WHERE id = ? RETURNING next_event_seq",
        )
        .bind(fmt_time(now()))
        .bind(run_id.to_string())
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("heartbeat run {run_id}")))?;
        let seq = int(&seq_row, "next_event_seq")? - 1;
        if seq > 10_000 {
            // Past the per-run event cap: drop the row, return the seq.
            return Ok(seq);
        }
        let message = message.map(|m| {
            paperclip_domain::redaction::redact_text(m)
                .chars()
                .take(8192)
                .collect::<String>()
        });
        let payload = payload.map(|v| {
            paperclip_domain::redaction::redact_value(v)
                .to_string()
                .chars()
                .take(65536)
                .collect::<String>()
        });
        sqlx::query(
            "INSERT INTO heartbeat_run_events (id, company_id, run_id, agent_id, seq, event_type, stream, level, message, payload, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(new_id().to_string())
        .bind(run.company_id.to_string())
        .bind(run_id.to_string())
        .bind(run.agent_id.to_string())
        .bind(seq)
        .bind(event_type)
        .bind(stream)
        .bind(level)
        .bind(message)
        .bind(payload)
        .bind(fmt_time(now()))
        .execute(&self.pool)
        .await?;
        Ok(seq)
    }

    pub async fn list_run_events(&self, run_id: Uuid) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT seq, event_type, stream, level, message, payload, created_at FROM heartbeat_run_events WHERE run_id = ? ORDER BY seq",
        )
        .bind(run_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            // Read-half redaction (Phase 8 contract section 9, S7):
            // write-side already redacts (`append_run_event`); the
            // walker reapplies here so rows seeded or written by
            // other paths still never echo credential material.
            out.push(paperclip_domain::redaction::redact_value(
                &serde_json::json!({
                    "seq": int(row, "seq")?,
                    "eventType": text(row, "event_type")?,
                    "stream": opt_text(row, "stream")?,
                    "level": opt_text(row, "level")?,
                    "message": opt_text(row, "message")?,
                    "payload": opt_json(row, "payload")?,
                    "createdAt": text(row, "created_at")?,
                }),
            ));
        }
        Ok(out)
    }

    // -- costs & budgets -----------------------------------------------------

    /// Insert a cost event idempotently; replay of the same
    /// (company, idempotency_key) returns the existing row's id.
    pub async fn record_cost(&self, event: &CostEvent) -> StoreResult<Uuid> {
        if let Some(key) = &event.idempotency_key {
            let existing = sqlx::query(
                "SELECT id FROM cost_events WHERE company_id = ? AND idempotency_key = ?",
            )
            .bind(event.company_id.to_string())
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
            if let Some(row) = existing {
                return parse_uuid("id", &text(&row, "id")?);
            }
        }
        self.validate_same_company_ref("agents", "agent", event.agent_id, event.company_id)
            .await?;
        self.validate_same_company_ref("issues", "issue", event.issue_id, event.company_id)
            .await?;
        self.validate_same_company_ref("projects", "project", event.project_id, event.company_id)
            .await?;
        self.validate_same_company_ref(
            "heartbeat_runs",
            "heartbeat run",
            event.heartbeat_run_id,
            event.company_id,
        )
        .await?;
        sqlx::query(
            "INSERT INTO cost_events (id, company_id, agent_id, issue_id, project_id, heartbeat_run_id, \
             idempotency_key, provider, cost_status, model, amount_sub_cents, occurred_at, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(event.id.to_string())
        .bind(event.company_id.to_string())
        .bind(event.agent_id.map(|u| u.to_string()))
        .bind(event.issue_id.map(|u| u.to_string()))
        .bind(event.project_id.map(|u| u.to_string()))
        .bind(event.heartbeat_run_id.map(|u| u.to_string()))
        .bind(&event.idempotency_key)
        .bind(event.provider.as_deref().unwrap_or("unknown"))
        .bind(event.status.as_str())
        .bind(event.model.as_deref().unwrap_or("unknown"))
        .bind(event.amount_sub_cents)
        .bind(fmt_time(event.occurred_at))
        .bind(fmt_time(event.created_at))
        .execute(&self.pool)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(ref d) if d.is_unique_violation() => {
                StoreError::Conflict("concurrent cost insert with same idempotency key".to_owned())
            }
            other => constraint_conflict(
                other,
                "referenced agent, issue, project or heartbeat run belongs to another company or does not exist"
                    .to_owned(),
            ),
        })?;
        Ok(event.id)
    }

    pub async fn cost_summary(&self, company_id: Uuid) -> StoreResult<Value> {
        let total_row = sqlx::query(
            "SELECT COALESCE(SUM(amount_sub_cents), 0) AS total FROM cost_events WHERE company_id = ?",
        )
        .bind(company_id.to_string())
        .fetch_one(&self.pool)
        .await?;
        let total = int(&total_row, "total")?;
        let by_agent = sqlx::query(
            "SELECT agent_id, COALESCE(SUM(amount_sub_cents), 0) AS total FROM cost_events \
             WHERE company_id = ? GROUP BY agent_id ORDER BY total DESC",
        )
        .bind(company_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut agents = Vec::new();
        for row in &by_agent {
            agents.push(serde_json::json!({
                "agentId": opt_text(row, "agent_id")?,
                "amountSubCents": int(row, "total")?,
            }));
        }
        Ok(serde_json::json!({
            "companyId": company_id.to_string(),
            "totalAmountSubCents": total,
            "byAgent": agents,
        }))
    }

    pub async fn spent_this_month(&self, company_id: Uuid) -> StoreResult<i64> {
        let stamp = now();
        let month_start = format!(
            "{:04}-{:02}-01T00:00:00Z",
            stamp.year(),
            stamp.month() as u8
        );
        let row = sqlx::query(
            "SELECT COALESCE(SUM(amount_sub_cents), 0) AS total FROM cost_events WHERE company_id = ? AND occurred_at >= ?",
        )
        .bind(company_id.to_string())
        .bind(month_start)
        .fetch_one(&self.pool)
        .await?;
        int(&row, "total")
    }

    // -- activity & keys -----------------------------------------------------

    pub async fn log_activity(
        &self,
        company_id: Uuid,
        actor_type: &str,
        actor_id: &str,
        action: &str,
        entity_type: &str,
        entity_id: &str,
        agent_id: Option<Uuid>,
        run_id: Option<Uuid>,
        details: &Value,
    ) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO activity_log (id, company_id, actor_type, actor_id, action, entity_type, entity_id, agent_id, run_id, details, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(new_id().to_string())
        .bind(company_id.to_string())
        .bind(actor_type)
        .bind(actor_id)
        .bind(action)
        .bind(entity_type)
        .bind(entity_id)
        .bind(agent_id.map(|u| u.to_string()))
        .bind(run_id.map(|u| u.to_string()))
        .bind(paperclip_domain::redaction::redact_value(details).to_string())
        .bind(fmt_time(now()))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    fn activity_value(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
        // `runId` joins the projection (Phase 8 contract section 9,
        // S7 WS runId): the live payload reads it from here.
        // `details` stays unprojected as before. The walker applies
        // on read (S7) even though `log_activity` redacts on write.
        Ok(paperclip_domain::redaction::redact_value(
            &serde_json::json!({
                "id": text(row, "id")?,
                "actorType": text(row, "actor_type")?,
                "actorId": text(row, "actor_id")?,
                "action": text(row, "action")?,
                "entityType": text(row, "entity_type")?,
                "entityId": text(row, "entity_id")?,
                "agentId": opt_text(row, "agent_id")?,
                "runId": opt_text(row, "run_id")?,
                "createdAt": text(row, "created_at")?,
            }),
        ))
    }

    pub async fn list_activity(&self, company_id: Uuid, limit: i64) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id, actor_type, actor_id, action, entity_type, entity_id, agent_id, run_id, created_at \
             FROM activity_log WHERE company_id = ? ORDER BY created_at DESC, id DESC LIMIT ?",
        )
        .bind(company_id.to_string())
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(Self::activity_value).collect()
    }

    /// Activity rows strictly after the `(created_at, id)` cursor,
    /// oldest first. Canonical fixed-width timestamps make the
    /// lexical tuple comparison chronological on both engines. With
    /// no cursor, returns the oldest rows first (up to `limit`).
    pub async fn list_activity_since(
        &self,
        company_id: Uuid,
        after: Option<&(String, String)>,
        limit: i64,
    ) -> StoreResult<Vec<Value>> {
        let rows = match after {
            Some((created_at, id)) => {
                sqlx::query(
                    "SELECT id, actor_type, actor_id, action, entity_type, entity_id, agent_id, run_id, created_at \
                     FROM activity_log WHERE company_id = ? AND (created_at, id) > (?, ?) \
                     ORDER BY created_at ASC, id ASC LIMIT ?",
                )
                .bind(company_id.to_string())
                .bind(created_at)
                .bind(id)
                .bind(limit)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query(
                    "SELECT id, actor_type, actor_id, action, entity_type, entity_id, agent_id, run_id, created_at \
                     FROM activity_log WHERE company_id = ? ORDER BY created_at ASC, id ASC LIMIT ?",
                )
                .bind(company_id.to_string())
                .bind(limit)
                .fetch_all(&self.pool)
                .await?
            }
        };
        rows.iter().map(Self::activity_value).collect()
    }

    pub async fn insert_agent_key(
        &self,
        agent_id: Uuid,
        company_id: Uuid,
        name: &str,
        key_hash: &str,
        responsible_user_id: &str,
    ) -> StoreResult<Uuid> {
        let id = new_id();
        sqlx::query(
            "INSERT INTO agent_api_keys (id, agent_id, company_id, name, key_hash, responsible_user_id, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(agent_id.to_string())
        .bind(company_id.to_string())
        .bind(name)
        .bind(key_hash)
        .bind(responsible_user_id)
        .bind(fmt_time(now()))
        .execute(&self.pool)
        .await?;
        Ok(id)
    }

    /// (agent_id, company_id, responsible_user_id) for a live key hash.
    pub async fn agent_by_key_hash(
        &self,
        key_hash: &str,
    ) -> StoreResult<Option<(Uuid, Uuid, String)>> {
        let row = sqlx::query(
            "SELECT agent_id, company_id, responsible_user_id FROM agent_api_keys \
             WHERE key_hash = ? AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > ?)",
        )
        .bind(key_hash)
        .bind(fmt_time(now()))
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some((
                parse_uuid("agent_id", &text(&row, "agent_id")?)?,
                parse_uuid("company_id", &text(&row, "company_id")?)?,
                text(&row, "responsible_user_id")?,
            ))),
            None => Ok(None),
        }
    }

    pub async fn revoke_agent_key(&self, key_id: Uuid) -> StoreResult<()> {
        sqlx::query("UPDATE agent_api_keys SET revoked_at = ? WHERE id = ?")
            .bind(fmt_time(now()))
            .bind(key_id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // -- routines ------------------------------------------------------------

    pub async fn create_routine(
        &self,
        company_id: Uuid,
        title: &str,
        project_id: Option<Uuid>,
        goal_id: Option<Uuid>,
        assignee_agent_id: Option<Uuid>,
        priority: IssuePriority,
    ) -> StoreResult<Value> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO routines (id, company_id, title, project_id, goal_id, assignee_agent_id, priority, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(title)
        .bind(project_id.map(|u| u.to_string()))
        .bind(goal_id.map(|u| u.to_string()))
        .bind(assignee_agent_id.map(|u| u.to_string()))
        .bind(priority.as_str())
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        self.get_routine(id).await
    }

    pub async fn get_routine(&self, id: Uuid) -> StoreResult<Value> {
        let row = sqlx::query("SELECT * FROM routines WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("routine {id}")))?;
        Ok(serde_json::json!({
            "id": text(&row, "id")?,
            "companyId": text(&row, "company_id")?,
            "title": text(&row, "title")?,
            "status": text(&row, "status")?,
            "priority": text(&row, "priority")?,
            "projectId": opt_text(&row, "project_id")?,
            "goalId": opt_text(&row, "goal_id")?,
            "assigneeAgentId": opt_text(&row, "assignee_agent_id")?,
            "lastTriggeredAt": opt_text(&row, "last_triggered_at")?,
            "createdAt": text(&row, "created_at")?,
            "updatedAt": text(&row, "updated_at")?,
        }))
    }

    pub async fn list_routines(&self, company_id: Uuid) -> StoreResult<Vec<Value>> {
        let rows =
            sqlx::query("SELECT id FROM routines WHERE company_id = ? ORDER BY created_at, id")
                .bind(company_id.to_string())
                .fetch_all(&self.pool)
                .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(
                self.get_routine(parse_uuid("id", &text(row, "id")?)?)
                    .await?,
            );
        }
        Ok(out)
    }

    pub async fn set_routine_status(&self, id: Uuid, status: &str) -> StoreResult<Value> {
        sqlx::query("UPDATE routines SET status = ?, updated_at = ? WHERE id = ?")
            .bind(status)
            .bind(fmt_time(now()))
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        self.get_routine(id).await
    }

    pub async fn create_routine_trigger(
        &self,
        company_id: Uuid,
        routine_id: Uuid,
        kind: &str,
        cron_expression: Option<&str>,
        timezone: Option<&str>,
        next_run_at: Option<OffsetDateTime>,
        public_id: Option<&str>,
    ) -> StoreResult<Uuid> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO routine_triggers (id, company_id, routine_id, kind, cron_expression, timezone, next_run_at, public_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(routine_id.to_string())
        .bind(kind)
        .bind(cron_expression)
        .bind(timezone)
        .bind(next_run_at.map(fmt_time))
        .bind(public_id)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(ref d) if d.is_unique_violation() => {
                StoreError::Conflict("public_id already exists".to_owned())
            }
            other => StoreError::Database(other),
        })?;
        Ok(id)
    }

    /// Enabled schedule triggers whose next fire time has arrived.
    pub async fn due_schedule_triggers(&self, now_text: &str) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT * FROM routine_triggers WHERE enabled = 1 AND archived = 0 AND kind = 'schedule' \
             AND next_run_at IS NOT NULL AND next_run_at <= ? ORDER BY next_run_at, id",
        )
        .bind(now_text)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(serde_json::json!({
                "id": text(row, "id")?,
                "companyId": text(row, "company_id")?,
                "routineId": text(row, "routine_id")?,
                "kind": text(row, "kind")?,
                "cronExpression": opt_text(row, "cron_expression")?,
                "timezone": opt_text(row, "timezone")?,
                "nextRunAt": opt_text(row, "next_run_at")?,
            }));
        }
        Ok(out)
    }

    pub async fn mark_trigger_fired(
        &self,
        trigger_id: Uuid,
        next_run_at: Option<OffsetDateTime>,
        result: &str,
    ) -> StoreResult<()> {
        sqlx::query(
            "UPDATE routine_triggers SET last_fired_at = ?, next_run_at = ?, last_result = ?, updated_at = ? WHERE id = ?",
        )
        .bind(fmt_time(now()))
        .bind(next_run_at.map(fmt_time))
        .bind(result)
        .bind(fmt_time(now()))
        .bind(trigger_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// CAS form of `mark_trigger_fired`: only fires when the trigger's
    /// current `next_run_at` still equals `expected_next_run_at_text`
    /// (another worker has not already claimed this slot). Returns
    /// whether the update landed.
    pub async fn mark_trigger_fired_cas(
        &self,
        trigger_id: Uuid,
        expected_next_run_at_text: &str,
        next_run_at: Option<OffsetDateTime>,
        result: &str,
    ) -> StoreResult<bool> {
        let result_row = sqlx::query(
            "UPDATE routine_triggers SET last_fired_at = ?, next_run_at = ?, last_result = ?, updated_at = ? WHERE id = ? AND next_run_at = ?",
        )
        .bind(fmt_time(now()))
        .bind(next_run_at.map(fmt_time))
        .bind(result)
        .bind(fmt_time(now()))
        .bind(trigger_id.to_string())
        .bind(expected_next_run_at_text)
        .execute(&self.pool)
        .await?;
        Ok(result_row.rows_affected() == 1)
    }

    pub async fn set_trigger_enabled(&self, trigger_id: Uuid, enabled: bool) -> StoreResult<()> {
        sqlx::query("UPDATE routine_triggers SET enabled = ?, updated_at = ? WHERE id = ?")
            .bind(enabled as i64)
            .bind(fmt_time(now()))
            .bind(trigger_id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn trigger_by_public_id(&self, public_id: &str) -> StoreResult<Value> {
        let row = sqlx::query("SELECT * FROM routine_triggers WHERE public_id = ?")
            .bind(public_id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| {
                StoreError::NotFound(format!("routine trigger public_id {public_id}"))
            })?;
        Ok(serde_json::json!({
            "id": text(&row, "id")?,
            "companyId": text(&row, "company_id")?,
            "routineId": text(&row, "routine_id")?,
            "kind": text(&row, "kind")?,
            "enabled": int(&row, "enabled")? != 0,
            "archived": int(&row, "archived")? != 0,
            "signingMode": opt_text(&row, "signing_mode")?,
            // Webhook fire authentication inputs (Phase 8 contract
            // section 9): the secret reference and replay window the
            // public fire route verifies against. Server-side only.
            "secretId": opt_text(&row, "secret_id")?,
            "replayWindowSec": opt_int(&row, "replay_window_sec")?,
            "lastWebhookDelivery": opt_text(&row, "last_webhook_delivery")?,
        }))
    }

    /// Attach (or clear, with `None`) the HMAC secret reference and
    /// replay window a webhook trigger verifies fire requests
    /// against (Phase 8 contract section 9). Unknown trigger →
    /// `NotFound`.
    pub async fn set_routine_trigger_webhook_secret(
        &self,
        trigger_id: Uuid,
        secret_id: Option<Uuid>,
        replay_window_sec: Option<i64>,
    ) -> StoreResult<()> {
        let result = sqlx::query(
            "UPDATE routine_triggers SET secret_id = ?, replay_window_sec = ?, updated_at = ? \
             WHERE id = ?",
        )
        .bind(secret_id.map(|id| id.to_string()))
        .bind(replay_window_sec)
        .bind(fmt_time(now()))
        .bind(trigger_id.to_string())
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!(
                "routine trigger {trigger_id}"
            )));
        }
        Ok(())
    }

    pub async fn insert_routine_run(
        &self,
        company_id: Uuid,
        routine_id: Uuid,
        trigger_id: Option<Uuid>,
        source: &str,
        linked_issue_id: Option<Uuid>,
        status: &str,
    ) -> StoreResult<Uuid> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO routine_runs (id, company_id, routine_id, trigger_id, source, status, triggered_at, linked_issue_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(routine_id.to_string())
        .bind(trigger_id.map(|u| u.to_string()))
        .bind(source)
        .bind(status)
        .bind(&stamp)
        .bind(linked_issue_id.map(|u| u.to_string()))
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "UPDATE routines SET last_triggered_at = ?, last_enqueued_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&stamp)
        .bind(&stamp)
        .bind(&stamp)
        .bind(routine_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(id)
    }

    pub async fn list_routine_runs(&self, routine_id: Uuid) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id, source, status, triggered_at, linked_issue_id, failure_reason FROM routine_runs \
             WHERE routine_id = ? ORDER BY created_at DESC, id DESC",
        )
        .bind(routine_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(serde_json::json!({
                "id": text(row, "id")?,
                "source": text(row, "source")?,
                "status": text(row, "status")?,
                "triggeredAt": text(row, "triggered_at")?,
                "linkedIssueId": opt_text(row, "linked_issue_id")?,
                "failureReason": opt_text(row, "failure_reason")?,
            }));
        }
        Ok(out)
    }

    // -- budget policies & incidents -----------------------------------------

    pub async fn upsert_budget_policy(
        &self,
        company_id: Uuid,
        scope_type: &str,
        scope_id: &str,
        window_kind: &str,
        amount_cents: i64,
        warn_percent: i64,
        hard_stop_enabled: bool,
    ) -> StoreResult<Value> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO budget_policies (id, company_id, scope_type, scope_id, window_kind, amount_cents, warn_percent, hard_stop_enabled, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (company_id, scope_type, scope_id, metric, window_kind) DO UPDATE SET \
               amount_cents = excluded.amount_cents, warn_percent = excluded.warn_percent, \
               hard_stop_enabled = excluded.hard_stop_enabled, updated_at = excluded.updated_at",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(scope_type)
        .bind(scope_id)
        .bind(window_kind)
        .bind(amount_cents)
        .bind(warn_percent)
        .bind(hard_stop_enabled as i64)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        let row = sqlx::query(
            "SELECT * FROM budget_policies WHERE company_id = ? AND scope_type = ? AND scope_id = ? AND metric = 'billed_cents' AND window_kind = ?",
        )
        .bind(company_id.to_string())
        .bind(scope_type)
        .bind(scope_id)
        .bind(window_kind)
        .fetch_one(&self.pool)
        .await?;
        Ok(serde_json::json!({
            "id": text(&row, "id")?,
            "companyId": text(&row, "company_id")?,
            "scopeType": text(&row, "scope_type")?,
            "scopeId": text(&row, "scope_id")?,
            "windowKind": text(&row, "window_kind")?,
            "amountCents": int(&row, "amount_cents")?,
            "warnPercent": int(&row, "warn_percent")?,
            "hardStopEnabled": int(&row, "hard_stop_enabled")? != 0,
        }))
    }

    pub async fn list_budget_policies(&self, company_id: Uuid) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT * FROM budget_policies WHERE company_id = ? ORDER BY created_at, id",
        )
        .bind(company_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(serde_json::json!({
                "id": text(row, "id")?,
                "scopeType": text(row, "scope_type")?,
                "scopeId": text(row, "scope_id")?,
                "windowKind": text(row, "window_kind")?,
                "amountCents": int(row, "amount_cents")?,
                "hardStopEnabled": int(row, "hard_stop_enabled")? != 0,
                "isActive": int(row, "is_active")? != 0,
            }));
        }
        Ok(out)
    }

    /// Open an incident once per (policy, window, threshold): concurrent or
    /// repeated hard-stop evaluations return the existing open incident.
    pub async fn open_budget_incident(
        &self,
        company_id: Uuid,
        policy_id: Uuid,
        scope_type: &str,
        scope_id: &str,
        window_kind: &str,
        window_start: OffsetDateTime,
        window_end: OffsetDateTime,
        threshold_type: &str,
        amount_limit_cents: i64,
        amount_observed_sub_cents: i64,
        approval_id: Option<Uuid>,
    ) -> StoreResult<Uuid> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO budget_incidents (id, company_id, policy_id, scope_type, scope_id, metric, window_kind, \
             window_start, window_end, threshold_type, amount_limit, amount_observed_sub_cents, approval_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'billed_cents', ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (policy_id, window_start, threshold_type) WHERE status = 'open' DO NOTHING",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(policy_id.to_string())
        .bind(scope_type)
        .bind(scope_id)
        .bind(window_kind)
        .bind(fmt_time(window_start))
        .bind(fmt_time(window_end))
        .bind(threshold_type)
        .bind(amount_limit_cents)
        .bind(amount_observed_sub_cents)
        .bind(approval_id.map(|u| u.to_string()))
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        let row = sqlx::query(
            "SELECT id FROM budget_incidents WHERE policy_id = ? AND window_start = ? AND threshold_type = ? AND status = 'open'",
        )
        .bind(policy_id.to_string())
        .bind(fmt_time(window_start))
        .bind(threshold_type)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| StoreError::NotFound("budget incident just opened".to_owned()))?;
        parse_uuid("id", &text(&row, "id")?)
    }
}

/// Fields an agent update may change. `None` leaves the column untouched.
#[derive(Default)]
pub struct AgentUpdate {
    pub name: Option<String>,
    pub title: Option<Option<String>>,
    pub role: Option<AgentRole>,
    pub status: Option<AgentStatus>,
    pub reports_to: Option<Option<Uuid>>,
    pub capabilities: Option<Option<String>>,
    pub adapter_config: Option<Value>,
    pub runtime_config: Option<Value>,
    pub budget_monthly_cents: Option<i64>,
}

/// Fields an issue update may change.
#[derive(Default)]
pub struct IssueUpdate {
    pub title: Option<String>,
    pub description: Option<Option<String>>,
    pub priority: Option<IssuePriority>,
    pub assignee_agent_id: Option<Option<Uuid>>,
    pub assignee_user_id: Option<Option<String>>,
}

impl Store {
    pub async fn update_company(
        &self,
        id: Uuid,
        name: Option<&str>,
        description: Option<Option<&str>>,
        status: Option<CompanyStatus>,
        budget_monthly_cents: Option<i64>,
        require_board_approval_for_new_agents: Option<bool>,
    ) -> StoreResult<Company> {
        let cur = self.get_company(id).await?;
        sqlx::query(
            "UPDATE companies SET name = ?, description = ?, status = ?, budget_monthly_cents = ?,              require_board_approval_for_new_agents = ?, updated_at = ? WHERE id = ?",
        )
        .bind(name.unwrap_or(&cur.name))
        .bind(description.unwrap_or(cur.description.as_deref()))
        .bind(status.unwrap_or(cur.status).as_str())
        .bind(budget_monthly_cents.unwrap_or(cur.budget_monthly_cents))
        .bind(
            require_board_approval_for_new_agents
                .unwrap_or(cur.require_board_approval_for_new_agents) as i64,
        )
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        self.get_company(id).await
    }

    pub async fn set_company_budget(&self, id: Uuid, monthly_cents: i64) -> StoreResult<Company> {
        self.update_company(id, None, None, None, Some(monthly_cents), None)
            .await
    }

    /// Archive is the Phase-1 company delete: children keep FK integrity
    /// (upstream hard-delete cascades are a Phase-2 portability feature).
    pub async fn archive_company(&self, id: Uuid) -> StoreResult<Company> {
        self.update_company(id, None, None, Some(CompanyStatus::Archived), None, None)
            .await
    }

    pub async fn update_agent(&self, id: Uuid, upd: AgentUpdate) -> StoreResult<Agent> {
        // Conflict (not InvalidData): API layers map InvalidData to 500,
        // while a negative budget is a client error (409).
        if let Some(budget) = upd.budget_monthly_cents
            && budget < 0
        {
            return Err(StoreError::Conflict(
                "budget_monthly_cents must not be negative".to_owned(),
            ));
        }
        let cur = self.get_agent(id).await?;
        sqlx::query(
            "UPDATE agents SET name = ?, title = ?, role = ?, status = ?, reports_to = ?,              capabilities = ?, adapter_config = ?, runtime_config = ?, budget_monthly_cents = ?, updated_at = ? WHERE id = ?",
        )
        .bind(upd.name.unwrap_or(cur.name.clone()))
        .bind(upd.title.unwrap_or(cur.title.clone()))
        .bind(upd.role.unwrap_or(cur.role).as_str())
        .bind(upd.status.unwrap_or(cur.status).as_str())
        .bind(upd.reports_to.unwrap_or(cur.reports_to).map(|u| u.to_string()))
        .bind(upd.capabilities.unwrap_or(cur.capabilities.clone()))
        .bind(upd.adapter_config.unwrap_or(cur.adapter_config.clone()).to_string())
        .bind(upd.runtime_config.unwrap_or(cur.runtime_config.clone()).to_string())
        .bind(upd.budget_monthly_cents.unwrap_or(cur.budget_monthly_cents))
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        self.get_agent(id).await
    }

    /// Terminate is the Phase-1 agent delete (FK-safe soft delete).
    pub async fn terminate_agent(&self, id: Uuid) -> StoreResult<Agent> {
        let agent = self
            .update_agent(
                id,
                AgentUpdate {
                    status: Some(AgentStatus::Terminated),
                    ..Default::default()
                },
            )
            .await?;
        // Termination revokes every live API key so a terminated agent
        // cannot authenticate again.
        sqlx::query(
            "UPDATE agent_api_keys SET revoked_at = ? WHERE agent_id = ? AND revoked_at IS NULL",
        )
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(agent)
    }

    pub async fn list_agent_keys(&self, agent_id: Uuid) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id, name, responsible_user_id, expires_at, last_used_at, revoked_at, created_at              FROM agent_api_keys WHERE agent_id = ? ORDER BY created_at, id",
        )
        .bind(agent_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(serde_json::json!({
                "id": text(row, "id")?,
                "name": text(row, "name")?,
                "responsibleUserId": text(row, "responsible_user_id")?,
                "expiresAt": opt_text(row, "expires_at")?,
                "lastUsedAt": opt_text(row, "last_used_at")?,
                "revokedAt": opt_text(row, "revoked_at")?,
                "createdAt": text(row, "created_at")?,
            }));
        }
        Ok(out)
    }

    /// Distinct agents with at least one queued run (dispatcher input).
    pub async fn agents_with_queued_runs(&self) -> StoreResult<Vec<Uuid>> {
        let rows = sqlx::query(
            "SELECT DISTINCT agent_id FROM heartbeat_runs WHERE status = 'queued' ORDER BY agent_id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(parse_uuid("agent_id", &text(row, "agent_id")?)?);
        }
        Ok(out)
    }

    pub async fn update_goal(
        &self,
        id: Uuid,
        title: Option<&str>,
        description: Option<Option<&str>>,
        status: Option<GoalStatus>,
        level: Option<GoalLevel>,
    ) -> StoreResult<Goal> {
        let cur = self.get_goal(id).await?;
        sqlx::query(
            "UPDATE goals SET title = ?, description = ?, status = ?, level = ?, updated_at = ? WHERE id = ?",
        )
        .bind(title.unwrap_or(&cur.title))
        .bind(description.unwrap_or(cur.description.as_deref()))
        .bind(status.unwrap_or(cur.status).as_str())
        .bind(level.unwrap_or(cur.level).as_str())
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        self.get_goal(id).await
    }

    /// Soft delete: goals cancel rather than vanish under project FKs.
    pub async fn delete_goal(&self, id: Uuid) -> StoreResult<Goal> {
        self.update_goal(id, None, None, Some(GoalStatus::Cancelled), None)
            .await
    }

    pub async fn update_project(
        &self,
        id: Uuid,
        name: Option<&str>,
        description: Option<Option<&str>>,
        status: Option<ProjectStatus>,
        goal_id: Option<Option<Uuid>>,
        lead_agent_id: Option<Option<Uuid>>,
    ) -> StoreResult<Project> {
        let cur = self.get_project(id).await?;
        sqlx::query(
            "UPDATE projects SET name = ?, description = ?, status = ?, goal_id = ?, lead_agent_id = ?, updated_at = ? WHERE id = ?",
        )
        .bind(name.unwrap_or(&cur.name))
        .bind(description.unwrap_or(cur.description.as_deref()))
        .bind(status.unwrap_or(cur.status).as_str())
        .bind(goal_id.unwrap_or(cur.goal_id).map(|u| u.to_string()))
        .bind(lead_agent_id.unwrap_or(cur.lead_agent_id).map(|u| u.to_string()))
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        self.get_project(id).await
    }

    /// Soft delete via archived_at (upstream archives; hard delete later).
    pub async fn delete_project(&self, id: Uuid) -> StoreResult<Project> {
        sqlx::query("UPDATE projects SET archived_at = ?, updated_at = ? WHERE id = ?")
            .bind(fmt_time(now()))
            .bind(fmt_time(now()))
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        self.get_project(id).await
    }

    pub async fn update_issue(&self, id: Uuid, upd: IssueUpdate) -> StoreResult<Issue> {
        let cur = self.get_issue(id).await?;
        let assignee_agent = upd.assignee_agent_id.unwrap_or(cur.assignee_agent_id);
        let assignee_user = upd
            .assignee_user_id
            .unwrap_or_else(|| cur.assignee_user_id.clone());
        if assignee_agent.is_some() && assignee_user.is_some() {
            return Err(StoreError::Conflict(
                "issue can only have one assignee".to_owned(),
            ));
        }
        sqlx::query(
            "UPDATE issues SET title = ?, description = ?, priority = ?, assignee_agent_id = ?,              assignee_user_id = ?, updated_at = ? WHERE id = ?",
        )
        .bind(upd.title.unwrap_or(cur.title.clone()))
        .bind(upd.description.unwrap_or(cur.description.clone()))
        .bind(upd.priority.unwrap_or(cur.priority).as_str())
        .bind(assignee_agent.map(|u| u.to_string()))
        .bind(assignee_user)
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        self.get_issue(id).await
    }

    pub async fn delete_issue(&self, id: Uuid) -> StoreResult<()> {
        let res = sqlx::query("DELETE FROM issues WHERE id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        if res.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("issue {id}")));
        }
        Ok(())
    }

    pub async fn soft_delete_comment(
        &self,
        id: Uuid,
        deleted_by_agent_id: Option<Uuid>,
        deleted_by_user_id: Option<&str>,
    ) -> StoreResult<()> {
        sqlx::query(
            "UPDATE issue_comments SET deleted_at = ?, deleted_by_type = ?, deleted_by_agent_id = ?,              deleted_by_user_id = ?, updated_at = ? WHERE id = ? AND deleted_at IS NULL",
        )
        .bind(fmt_time(now()))
        .bind(if deleted_by_agent_id.is_some() { "agent" } else { "user" })
        .bind(deleted_by_agent_id.map(|u| u.to_string()))
        .bind(deleted_by_user_id)
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Board cancel: terminal settle with a cancellation error (CAS inside
    /// settle_run refuses already-terminal runs as Conflict).
    pub async fn cancel_run(&self, run_id: Uuid) -> StoreResult<HeartbeatRun> {
        self.settle_run(
            run_id,
            HeartbeatRunStatus::Cancelled,
            None,
            None,
            Some("cancelled by board"),
            None,
            None,
            None,
            None,
            None,
        )
        .await
    }
}

/// A board user (row of `"user"`). Db-local: the domain crate has no
/// user type. `password_hash` is deliberately NOT a field — it is only
/// ever read through `get_user_password_hash_by_email`, so this struct
/// is safe to serialize onto the wire as-is.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct User {
    pub id: Uuid,
    pub name: String,
    pub email: String,
    pub email_verified: bool,
    pub image: Option<String>,
    pub is_instance_admin: bool,
    #[serde(with = "paperclip_domain::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "paperclip_domain::rfc3339")]
    pub updated_at: OffsetDateTime,
}

/// A company secret row. Contains `ciphertext` — deliberately no
/// `Serialize` derive, so API layers must pick safe fields explicitly
/// and can never leak the ciphertext by serializing this struct.
#[derive(Debug, Clone, PartialEq)]
pub struct SecretRow {
    pub id: Uuid,
    pub company_id: Uuid,
    pub name: String,
    pub scope: String,
    pub ciphertext: String,
    pub version: i64,
    pub created_by_user_id: Option<String>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

fn user_from(row: &sqlx::any::AnyRow) -> StoreResult<User> {
    Ok(User {
        id: parse_uuid("id", &text(row, "id")?)?,
        name: text(row, "name")?,
        email: text(row, "email")?,
        email_verified: int(row, "email_verified")? != 0,
        image: opt_text(row, "image")?,
        is_instance_admin: int(row, "is_instance_admin")? != 0,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

fn secret_from(row: &sqlx::any::AnyRow) -> StoreResult<SecretRow> {
    Ok(SecretRow {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        name: text(row, "name")?,
        scope: text(row, "scope")?,
        ciphertext: text(row, "ciphertext")?,
        version: int(row, "version")?,
        created_by_user_id: opt_text(row, "created_by_user_id")?,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

impl Store {
    // -- users & instance admin -------------------------------------------

    /// Create a user. The SELECT pre-check gives the common duplicate
    /// its Conflict fast; the 0005 `lower(email)` unique index is the
    /// race-safe backstop, mapped to the same Conflict shape below.
    pub async fn create_user(
        &self,
        name: &str,
        email: &str,
        password_hash: Option<&str>,
    ) -> StoreResult<User> {
        let existing = sqlx::query("SELECT id FROM \"user\" WHERE email = ?")
            .bind(email)
            .fetch_optional(&self.pool)
            .await?;
        if existing.is_some() {
            return Err(StoreError::Conflict(format!(
                "user with email {email} already exists"
            )));
        }
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO \"user\" (id, name, email, email_verified, image, password_hash, is_instance_admin, created_at, updated_at) \
             VALUES (?, ?, ?, 0, NULL, ?, 0, ?, ?)",
        )
        .bind(id.to_string())
        .bind(name)
        .bind(email)
        .bind(password_hash)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(ref d) if d.is_unique_violation() => {
                StoreError::Conflict(format!("user with email {email} already exists"))
            }
            other => StoreError::Database(other),
        })?;
        self.get_user(id).await
    }

    pub async fn get_user(&self, id: Uuid) -> StoreResult<User> {
        let row = sqlx::query("SELECT * FROM \"user\" WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("user {id}")))?;
        user_from(&row)
    }

    pub async fn get_user_by_email(&self, email: &str) -> StoreResult<Option<User>> {
        let row = sqlx::query("SELECT * FROM \"user\" WHERE email = ?")
            .bind(email)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => Ok(Some(user_from(&row)?)),
            None => Ok(None),
        }
    }

    /// Stored password hash for an email (login verification only;
    /// `None` when the user is unknown or OAuth-only).
    pub async fn get_user_password_hash_by_email(
        &self,
        email: &str,
    ) -> StoreResult<Option<String>> {
        let row = sqlx::query("SELECT password_hash FROM \"user\" WHERE email = ?")
            .bind(email)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => opt_text(&row, "password_hash"),
            None => Ok(None),
        }
    }

    /// `name: None` keeps the current name; `image: None` keeps the
    /// current image, `Some(None)` clears it.
    pub async fn update_user_profile(
        &self,
        id: Uuid,
        name: Option<&str>,
        image: Option<Option<&str>>,
    ) -> StoreResult<User> {
        let cur = self.get_user(id).await?;
        sqlx::query("UPDATE \"user\" SET name = ?, image = ?, updated_at = ? WHERE id = ?")
            .bind(name.unwrap_or(&cur.name))
            .bind(match image {
                None => cur.image.clone(),
                Some(inner) => inner.map(str::to_owned),
            })
            .bind(fmt_time(now()))
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        self.get_user(id).await
    }

    pub async fn set_user_password_hash(&self, id: Uuid, password_hash: &str) -> StoreResult<()> {
        let res = sqlx::query("UPDATE \"user\" SET password_hash = ?, updated_at = ? WHERE id = ?")
            .bind(password_hash)
            .bind(fmt_time(now()))
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        if res.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("user {id}")));
        }
        Ok(())
    }

    pub async fn count_instance_admins(&self) -> StoreResult<i64> {
        let row = sqlx::query("SELECT COUNT(*) AS total FROM \"user\" WHERE is_instance_admin = 1")
            .fetch_one(&self.pool)
            .await?;
        int(&row, "total")
    }

    /// Every user (`"user"` row) in the instance. Raw `sqlx::Error` by
    /// contract: callers in the auth lane map it themselves.
    pub async fn count_users(&self) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) AS total FROM \"user\"")
            .fetch_one(&self.pool)
            .await
    }

    /// Companies where this user holds an active `user` membership
    /// (the `company_memberships` rows the board-claim grant path
    /// writes), ordered by `company_id` for a deterministic result.
    pub async fn list_user_company_ids(&self, user_id: Uuid) -> Result<Vec<Uuid>, sqlx::Error> {
        let rows = sqlx::query_scalar::<_, String>(
            "SELECT company_id FROM company_memberships \
             WHERE principal_type = 'user' AND principal_id = ? AND status = 'active' \
             ORDER BY company_id",
        )
        .bind(user_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|s| Uuid::parse_str(s).map_err(|e| sqlx::Error::Decode(Box::new(e))))
            .collect()
    }

    /// Atomically claim the first-admin slot: succeeds (true) only for
    /// the single user that transitions when no admin exists yet.
    pub async fn claim_first_admin(&self, user_id: Uuid) -> StoreResult<bool> {
        let res = sqlx::query(
            "UPDATE \"user\" SET is_instance_admin = 1, updated_at = ? WHERE id = ? \
             AND (SELECT COUNT(*) FROM \"user\" WHERE is_instance_admin = 1) = 0",
        )
        .bind(fmt_time(now()))
        .bind(user_id.to_string())
        .execute(&self.pool)
        .await;
        match res {
            Ok(res) => Ok(res.rows_affected() == 1),
            // Lost a concurrent claim race against the 0005 partial
            // unique index: another admin won, so this is a refusal,
            // not a failure. Every other error propagates.
            Err(sqlx::Error::Database(ref d)) if d.is_unique_violation() => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    // -- sessions ----------------------------------------------------------

    pub async fn create_session(
        &self,
        user_id: Uuid,
        token_hash: &str,
        expires_at: OffsetDateTime,
    ) -> StoreResult<Uuid> {
        let id = new_id();
        sqlx::query(
            "INSERT INTO sessions (id, user_id, token_hash, expires_at, created_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(user_id.to_string())
        .bind(token_hash)
        .bind(fmt_time(expires_at))
        .bind(fmt_time(now()))
        .execute(&self.pool)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                "session token already exists or user does not exist".to_owned(),
            )
        })?;
        Ok(id)
    }

    /// (session_id, user, expires_at) for a live session token hash.
    /// Expired sessions read as `None`. A hit best-effort touches
    /// `last_used_at` (failure to touch never fails the lookup).
    pub async fn get_session_user(
        &self,
        token_hash: &str,
    ) -> StoreResult<Option<(Uuid, User, OffsetDateTime)>> {
        let row = sqlx::query(
            "SELECT id, user_id, expires_at FROM sessions \
             WHERE token_hash = ? AND expires_at > ?",
        )
        .bind(token_hash)
        .bind(fmt_time(now()))
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let session_id = parse_uuid("id", &text(&row, "id")?)?;
        let user_id = parse_uuid("user_id", &text(&row, "user_id")?)?;
        let expires_at = parse_time("expires_at", &text(&row, "expires_at")?)?;
        let _ = sqlx::query("UPDATE sessions SET last_used_at = ? WHERE id = ?")
            .bind(fmt_time(now()))
            .bind(session_id.to_string())
            .execute(&self.pool)
            .await;
        let user = match self.get_user(user_id).await {
            Ok(user) => user,
            Err(StoreError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(Some((session_id, user, expires_at)))
    }

    pub async fn delete_session(&self, token_hash: &str) -> StoreResult<()> {
        sqlx::query("DELETE FROM sessions WHERE token_hash = ?")
            .bind(token_hash)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn delete_expired_sessions(&self) -> StoreResult<u64> {
        let res = sqlx::query("DELETE FROM sessions WHERE expires_at <= ?")
            .bind(fmt_time(now()))
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected())
    }

    // -- board claims & board keys -----------------------------------------

    pub async fn create_board_claim(
        &self,
        token_hash: &str,
        code_hash: &str,
        expires_at: OffsetDateTime,
    ) -> StoreResult<Uuid> {
        let id = new_id();
        sqlx::query(
            "INSERT INTO board_claims (id, token_hash, code_hash, expires_at, created_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(token_hash)
        .bind(code_hash)
        .bind(fmt_time(expires_at))
        .bind(fmt_time(now()))
        .execute(&self.pool)
        .await
        .map_err(|e| constraint_conflict(e, "board claim token already exists".to_owned()))?;
        Ok(id)
    }

    /// Claim row as JSON (`id`, `codeHash`, `expiresAt`, `usedAt`,
    /// `createdAt`) for server-side verification — `codeHash` is for
    /// comparing against a presented code, never for the wire. Rows
    /// are returned regardless of expiry; callers check `expiresAt`
    /// and `usedAt`.
    pub async fn get_board_claim(&self, token_hash: &str) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT id, code_hash, expires_at, used_at, created_at, attempts FROM board_claims \
             WHERE token_hash = ?",
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(serde_json::json!({
                "id": text(&row, "id")?,
                "codeHash": text(&row, "code_hash")?,
                "expiresAt": text(&row, "expires_at")?,
                "usedAt": opt_text(&row, "used_at")?,
                "createdAt": text(&row, "created_at")?,
                "attempts": int(&row, "attempts")?,
            }))),
            None => Ok(None),
        }
    }

    pub async fn mark_board_claim_used(&self, id: Uuid) -> StoreResult<()> {
        let res = sqlx::query("UPDATE board_claims SET used_at = ? WHERE id = ?")
            .bind(fmt_time(now()))
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        if res.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("board claim {id}")));
        }
        Ok(())
    }

    /// Atomically consume a board claim: stamps `used_at` only while
    /// the claim is still unused and unexpired, so exactly one caller
    /// wins (true) and every later caller loses (false). Raw
    /// `sqlx::Error` by contract.
    pub async fn consume_board_claim(&self, id: Uuid) -> Result<bool, sqlx::Error> {
        let stamp = fmt_time(now());
        let res = sqlx::query(
            "UPDATE board_claims SET used_at = ? \
             WHERE id = ? AND used_at IS NULL AND expires_at > ?",
        )
        .bind(&stamp)
        .bind(id.to_string())
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    /// Add one failed-attempt tick to a board claim and return the new
    /// count (`RowNotFound` when the claim does not exist). Raw
    /// `sqlx::Error` by contract.
    pub async fn bump_board_claim_attempts(&self, id: Uuid) -> Result<i64, sqlx::Error> {
        let row = sqlx::query(
            "UPDATE board_claims SET attempts = attempts + 1 WHERE id = ? RETURNING attempts",
        )
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
        row.try_get::<i64, _>("attempts")
    }

    /// (user_id, company_id, scopes_json) for a live board key hash;
    /// revoked and expired keys read as `None` (same filter as
    /// `agent_by_key_hash`).
    pub async fn get_board_key_by_hash(
        &self,
        hash: &str,
    ) -> StoreResult<Option<(Uuid, Option<Uuid>, Option<String>)>> {
        let row = sqlx::query(
            "SELECT user_id, company_id, scopes FROM board_api_keys \
             WHERE key_hash = ? AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > ?)",
        )
        .bind(hash)
        .bind(fmt_time(now()))
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some((
                parse_uuid("user_id", &text(&row, "user_id")?)?,
                opt_uuid(&row, "company_id")?,
                opt_text(&row, "scopes")?,
            ))),
            None => Ok(None),
        }
    }

    // -- company secrets -----------------------------------------------------

    pub async fn create_secret(
        &self,
        company_id: Uuid,
        name: &str,
        scope: &str,
        ciphertext: &str,
        created_by_user_id: Option<&str>,
    ) -> StoreResult<Uuid> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO company_secrets (id, company_id, name, scope, ciphertext, version, created_by_user_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 1, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(name)
        .bind(scope)
        .bind(ciphertext)
        .bind(created_by_user_id)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                format!("secret {scope}/{name} already exists for this company"),
            )
        })?;
        Ok(id)
    }

    pub async fn get_secret(&self, id: Uuid) -> StoreResult<Option<SecretRow>> {
        let row = sqlx::query("SELECT * FROM company_secrets WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => Ok(Some(secret_from(&row)?)),
            None => Ok(None),
        }
    }

    pub async fn get_secret_by_name(
        &self,
        company_id: Uuid,
        name: &str,
        scope: &str,
    ) -> StoreResult<Option<SecretRow>> {
        let row = sqlx::query(
            "SELECT * FROM company_secrets WHERE company_id = ? AND name = ? AND scope = ?",
        )
        .bind(company_id.to_string())
        .bind(name)
        .bind(scope)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(secret_from(&row)?)),
            None => Ok(None),
        }
    }

    /// All secrets in a company, including ciphertext (server-side
    /// use only; `SecretRow` has no `Serialize` by design).
    pub async fn list_secrets(&self, company_id: Uuid) -> StoreResult<Vec<SecretRow>> {
        let rows = sqlx::query(
            "SELECT * FROM company_secrets WHERE company_id = ? ORDER BY name, scope, id",
        )
        .bind(company_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(secret_from).collect()
    }

    /// Rotate a secret's ciphertext; returns the new version.
    pub async fn update_secret_ciphertext(&self, id: Uuid, ciphertext: &str) -> StoreResult<i64> {
        let row = sqlx::query(
            "UPDATE company_secrets SET ciphertext = ?, version = version + 1, updated_at = ? \
             WHERE id = ? RETURNING version",
        )
        .bind(ciphertext)
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("secret {id}")))?;
        int(&row, "version")
    }

    pub async fn delete_secret(&self, id: Uuid) -> StoreResult<()> {
        let res = sqlx::query("DELETE FROM company_secrets WHERE id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        if res.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("secret {id}")));
        }
        Ok(())
    }

    // -- run tokens ------------------------------------------------------------

    pub async fn set_run_token(
        &self,
        run_id: Uuid,
        token_hash: &str,
        expires_at: OffsetDateTime,
    ) -> StoreResult<()> {
        let res = sqlx::query(
            "UPDATE heartbeat_runs SET run_token_hash = ?, run_token_expires_at = ?, updated_at = ? \
             WHERE id = ?",
        )
        .bind(token_hash)
        .bind(fmt_time(expires_at))
        .bind(fmt_time(now()))
        .bind(run_id.to_string())
        .execute(&self.pool)
        .await?;
        if res.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("heartbeat run {run_id}")));
        }
        Ok(())
    }

    /// (company_id, agent_id, status, run_token_hash,
    /// run_token_expires_at) for extractor binding; `None` when the
    /// run is missing or carries no token. Expiry is returned raw for
    /// the caller to check against its own clock reading.
    pub async fn get_run_token_row(
        &self,
        run_id: Uuid,
    ) -> StoreResult<Option<(Uuid, Uuid, String, String, String)>> {
        let row = sqlx::query(
            "SELECT company_id, agent_id, status, run_token_hash, run_token_expires_at \
             FROM heartbeat_runs WHERE id = ? AND run_token_hash IS NOT NULL",
        )
        .bind(run_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some((
                parse_uuid("company_id", &text(&row, "company_id")?)?,
                parse_uuid("agent_id", &text(&row, "agent_id")?)?,
                text(&row, "status")?,
                text(&row, "run_token_hash")?,
                text(&row, "run_token_expires_at")?,
            ))),
            None => Ok(None),
        }
    }

    // -- company skills (Phase 8 contract section 3.6, migration
    //    0014) -------------------------------------------------------

    pub async fn list_company_skills(
        &self,
        company_id: Uuid,
        q: Option<&str>,
    ) -> StoreResult<Vec<Value>> {
        let pattern = q.map(|raw| {
            let escaped = raw
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            format!("%{}%", escaped.to_lowercase())
        });
        let rows = sqlx::query(
            "SELECT * FROM company_skills WHERE company_id = ? \
             AND (? IS NULL OR LOWER(name) LIKE ? ESCAPE '\\' \
                  OR LOWER(key) LIKE ? ESCAPE '\\' \
                  OR LOWER(slug) LIKE ? ESCAPE '\\' \
                  OR LOWER(COALESCE(description, '')) LIKE ? ESCAPE '\\') \
             ORDER BY name ASC, key ASC, id ASC",
        )
        .bind(company_id.to_string())
        .bind(pattern.clone())
        .bind(pattern.clone())
        .bind(pattern.clone())
        .bind(pattern.clone())
        .bind(pattern)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(company_skill_from).collect()
    }

    /// Seeding op only (contract section 3.3: no public POST route
    /// this phase). `slug` mirrors `key`; categories start empty.
    /// Duplicate `(company, key)` -> Conflict; bogus/absent
    /// company -> NotFound via `get_company`.
    pub async fn insert_company_skill(
        &self,
        company_id: Uuid,
        key: &str,
        name: &str,
        markdown: &str,
    ) -> StoreResult<Uuid> {
        self.get_company(company_id).await?;
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO company_skills \
                 (id, company_id, key, slug, name, description, markdown, \
                  categories_json, sharing_scope, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, NULL, ?, '[]', 'company', ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(key)
        .bind(key)
        .bind(name)
        .bind(markdown)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(ref d) if d.is_unique_violation() => StoreError::Conflict(
                "a skill with this key already exists in this company".to_owned(),
            ),
            other => StoreError::Database(other),
        })?;
        Ok(id)
    }

    /// One skill scoped to its company; absent or cross-company
    /// is `NotFound` (pinned return is `Value`, not `Option`).
    pub async fn get_company_skill(&self, company_id: Uuid, skill_id: Uuid) -> StoreResult<Value> {
        let row = sqlx::query("SELECT * FROM company_skills WHERE company_id = ? AND id = ?")
            .bind(company_id.to_string())
            .bind(skill_id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("company skill {skill_id}")))?;
        company_skill_from(&row)
    }

    // -- execution workspaces (Phase 8 contract section 3.6,
    //    migration 0015; read tier only) ---------------------------

    pub async fn get_execution_workspace(
        &self,
        id: Uuid,
        include_runtime_services: bool,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query("SELECT * FROM execution_workspaces WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => {
                let services = if include_runtime_services {
                    Some(self.workspace_runtime_services(&row, id).await?)
                } else {
                    None
                };
                Ok(Some(execution_workspace_value(&row, services)?))
            }
            None => Ok(None),
        }
    }

    /// All workspaces in a company, oldest first, without
    /// runtime services (store completeness; no list route this
    /// phase, contract section 3.4).
    pub async fn list_execution_workspaces(&self, company_id: Uuid) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT * FROM execution_workspaces WHERE company_id = ? \
             ORDER BY created_at ASC, id ASC",
        )
        .bind(company_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| execution_workspace_value(row, None))
            .collect()
    }

    /// The workspace linked from `issues.execution_workspace_id`
    /// (migration 0015), runtime services included; `None` when
    /// the issue is absent, unlinked, the workspace is gone, or
    /// the workspace belongs to another company (Phase 8 review
    /// LOW: a mislinked cross-company workspace id must not leak).
    pub async fn get_execution_workspace_for_issue(
        &self,
        issue_id: Uuid,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT w.* FROM execution_workspaces w \
             JOIN issues i ON i.execution_workspace_id = w.id \
             AND w.company_id = i.company_id WHERE i.id = ?",
        )
        .bind(issue_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => {
                let workspace_id = parse_uuid("id", &text(&row, "id")?)?;
                let services = self.workspace_runtime_services(&row, workspace_id).await?;
                Ok(Some(execution_workspace_value(&row, Some(services))?))
            }
            None => Ok(None),
        }
    }

    async fn workspace_runtime_services(
        &self,
        workspace_row: &sqlx::any::AnyRow,
        workspace_id: Uuid,
    ) -> StoreResult<Vec<Value>> {
        let company_id = text(workspace_row, "company_id")?;
        let rows = sqlx::query(
            "SELECT * FROM workspace_runtime_services \
             WHERE execution_workspace_id = ? AND company_id = ? \
             ORDER BY created_at ASC, id ASC",
        )
        .bind(workspace_id.to_string())
        .bind(company_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(workspace_runtime_service_value).collect()
    }

    // -- issue interactions (Phase 8 contract section 4.4, S2) ----

    /// Scoped interaction fetch (company + issue + id). The SRV
    /// resolver evaluator consumes the raw columns (policies,
    /// addressees, `sourceRunId`, payload, result) from this
    /// projection; presentation redaction is the handler's call.
    pub async fn get_interaction(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        interaction_id: Uuid,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT * FROM issue_thread_interactions \
             WHERE company_id = ? AND issue_id = ? AND id = ?",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(interaction_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(interaction_value(&row)?)),
            None => Ok(None),
        }
    }

    /// Terminal-once claim: `UPDATE ... WHERE status = 'pending'`;
    /// `None` means already resolved (or absent under this
    /// scope) — the caller maps that to 409 after its own scoped
    /// fetch. Returns the claimed row.
    pub async fn claim_interaction_resolution(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        interaction_id: Uuid,
        new_status: &str,
        result_json: &str,
        resolved_by_agent_id: Option<Uuid>,
        resolved_by_run_id: Option<Uuid>,
        resolved_by_user_id: Option<String>,
        stamp: &str,
    ) -> StoreResult<Option<Value>> {
        let mut conn = self.pool.acquire().await?;
        Self::claim_interaction_resolution_tx(
            &mut conn,
            company_id,
            issue_id,
            interaction_id,
            new_status,
            result_json,
            resolved_by_agent_id,
            resolved_by_run_id,
            resolved_by_user_id,
            stamp,
        )
        .await
    }

    /// Executor variant of `claim_interaction_resolution`: runs
    /// on the caller's transaction connection so the respond
    /// handler composes claim + delivery insert atomically
    /// (contract section 4.4 executor pin).
    pub async fn claim_interaction_resolution_tx(
        conn: &mut sqlx::AnyConnection,
        company_id: Uuid,
        issue_id: Uuid,
        interaction_id: Uuid,
        new_status: &str,
        result_json: &str,
        resolved_by_agent_id: Option<Uuid>,
        resolved_by_run_id: Option<Uuid>,
        resolved_by_user_id: Option<String>,
        stamp: &str,
    ) -> StoreResult<Option<Value>> {
        let updated = sqlx::query(
            "UPDATE issue_thread_interactions SET \
                 status = ?, result = ?, resolved_by_agent_id = ?, \
                 resolved_by_run_id = ?, resolved_by_user_id = ?, \
                 resolved_at = ?, updated_at = ? \
             WHERE company_id = ? AND issue_id = ? AND id = ? AND status = 'pending'",
        )
        .bind(new_status)
        .bind(result_json)
        .bind(resolved_by_agent_id.map(|id| id.to_string()))
        .bind(resolved_by_run_id.map(|id| id.to_string()))
        .bind(resolved_by_user_id)
        .bind(stamp)
        .bind(stamp)
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(interaction_id.to_string())
        .execute(&mut *conn)
        .await?;
        if updated.rows_affected() == 0 {
            return Ok(None);
        }
        let row = sqlx::query(
            "SELECT * FROM issue_thread_interactions \
             WHERE company_id = ? AND issue_id = ? AND id = ?",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(interaction_id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        match row {
            Some(row) => Ok(Some(interaction_value(&row)?)),
            None => Ok(None),
        }
    }

    /// One respond-delivery row (migration 0016). Persistence
    /// only — the delivery consumer is deferred (contract
    /// section 10); this op never claims a live delivery.
    pub async fn insert_question_delivery(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        interaction_id: Uuid,
        answered_by_agent_id: Option<Uuid>,
        answered_by_user_id: Option<String>,
        result_json: &str,
    ) -> StoreResult<Uuid> {
        let mut conn = self.pool.acquire().await?;
        Self::insert_question_delivery_tx(
            &mut conn,
            company_id,
            issue_id,
            interaction_id,
            answered_by_agent_id,
            answered_by_user_id,
            result_json,
        )
        .await
    }

    /// Executor variant of `insert_question_delivery` for the
    /// atomic claim+delivery respond transaction (section 4.4).
    pub async fn insert_question_delivery_tx(
        conn: &mut sqlx::AnyConnection,
        company_id: Uuid,
        issue_id: Uuid,
        interaction_id: Uuid,
        answered_by_agent_id: Option<Uuid>,
        answered_by_user_id: Option<String>,
        result_json: &str,
    ) -> StoreResult<Uuid> {
        let id = new_id();
        sqlx::query(
            "INSERT INTO issue_question_deliveries \
                 (id, company_id, issue_id, interaction_id, \
                  answered_by_agent_id, answered_by_user_id, result_json, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(interaction_id.to_string())
        .bind(answered_by_agent_id.map(|v| v.to_string()))
        .bind(answered_by_user_id)
        .bind(result_json)
        .bind(fmt_time(now()))
        .execute(&mut *conn)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                "referenced company, issue, interaction or agent does not exist in this scope"
                    .to_owned(),
            )
        })?;
        Ok(id)
    }

    /// Board dismiss: stamps `dismissed_at`/`dismissed_by_user_id`
    /// only (no status claim, no wake — section 4.2). `None` when
    /// already dismissed or absent under this scope (second
    /// concurrent dismiss -> 409 at the handler).
    pub async fn dismiss_interaction(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        interaction_id: Uuid,
        dismissed_by_user_id: String,
        stamp: &str,
    ) -> StoreResult<Option<Value>> {
        let updated = sqlx::query(
            "UPDATE issue_thread_interactions SET \
                 dismissed_at = ?, dismissed_by_user_id = ?, updated_at = ? \
             WHERE company_id = ? AND issue_id = ? AND id = ? AND dismissed_at IS NULL",
        )
        .bind(stamp)
        .bind(&dismissed_by_user_id)
        .bind(stamp)
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(interaction_id.to_string())
        .execute(&self.pool)
        .await?;
        if updated.rows_affected() == 0 {
            return Ok(None);
        }
        self.get_interaction(company_id, issue_id, interaction_id)
            .await
    }

    // -- environments (Phase 7 contract section 6.1, migration 0009) ------
    //
    // Instance-scoped registry ops mirroring the pinned semantics the
    // handlers ran as pool SQL: duplicate name -> `Conflict`, second
    // `local` driver (create or patch-to-local excluding self) ->
    // `Conflict`, COALESCE keep-unchanged update with `updated_at`
    // bump, unparseable stored JSON -> `InvalidJson`.

    pub async fn create_environment(
        &self,
        name: &str,
        description: Option<&str>,
        driver: &str,
        status: Option<&str>,
        config: &Value,
        env_vars: &Value,
        metadata: &Value,
    ) -> StoreResult<EnvironmentRow> {
        // `status` None => `active` (Phase 8 contract section 7
        // pinned signature); enum validation is the handler's.
        let config_text = serde_json::to_string(config)
            .map_err(|e| StoreError::InvalidData("config".to_owned(), e.to_string()))?;
        let env_vars_text = serde_json::to_string(env_vars)
            .map_err(|e| StoreError::InvalidData("env_vars".to_owned(), e.to_string()))?;
        let metadata_text = serde_json::to_string(metadata)
            .map_err(|e| StoreError::InvalidData("metadata".to_owned(), e.to_string()))?;
        let id = new_id();
        let stamp = fmt_time(now());
        let mut tx = self.pool.begin().await?;
        let name_taken = sqlx::query_scalar::<_, i64>("SELECT 1 FROM environments WHERE name = ?")
            .bind(name)
            .fetch_optional(&mut *tx)
            .await?;
        if name_taken.is_some() {
            return Err(StoreError::Conflict(
                "an environment with this name already exists".to_owned(),
            ));
        }
        if driver == "local" {
            let local_taken = sqlx::query_scalar::<_, i64>(
                "SELECT 1 FROM environments WHERE driver = 'local' LIMIT 1",
            )
            .fetch_optional(&mut *tx)
            .await?;
            if local_taken.is_some() {
                return Err(StoreError::Conflict(
                    "A local environment already exists for this instance.".to_owned(),
                ));
            }
        }
        let inserted = sqlx::query(
            "INSERT INTO environments \
                 (id, name, description, driver, status, config_json, env_vars_json, metadata_json, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(name)
        .bind(description)
        .bind(driver)
        .bind(status.unwrap_or("active"))
        .bind(&config_text)
        .bind(&env_vars_text)
        .bind(&metadata_text)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await;
        // Race backstops (migration 0017): the name UNIQUE and
        // the partial `environments_local_driver_idx` both
        // surface as unique violations; map by driver message
        // so a lost local race is not mislabeled as a name clash.
        if let Err(err) = inserted {
            return Err(environment_unique_conflict(err));
        }
        tx.commit().await?;
        self.get_environment(id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("environment {id}")))
    }

    pub async fn get_environment(&self, id: Uuid) -> StoreResult<Option<EnvironmentRow>> {
        let row = sqlx::query("SELECT * FROM environments WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => Ok(Some(environment_from(&row)?)),
            None => Ok(None),
        }
    }

    pub async fn list_environments(
        &self,
        status: Option<&str>,
        driver: Option<&str>,
    ) -> StoreResult<Vec<EnvironmentRow>> {
        let rows = sqlx::query(
            "SELECT * FROM environments \
             WHERE (? IS NULL OR status = ?) AND (? IS NULL OR driver = ?) \
             ORDER BY created_at ASC, name ASC",
        )
        .bind(status)
        .bind(status)
        .bind(driver)
        .bind(driver)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(environment_from).collect()
    }

    /// Keep-unchanged update with null-clearing (Phase 8 contract
    /// section 7 pinned signature; encoding recorded here):
    /// outer `None` keeps the stored value for every field;
    /// `description: Some(None)` clears to NULL; `metadata:
    /// Some(None)` clears to stored `'{}'` (presentation shows
    /// null; stored `{}` vs upstream null is the recorded
    /// divergence). `name: Some(..)` renames (duplicate excluding
    /// self -> `Conflict`). Patching an absent row is `NotFound`;
    /// moving the row to `driver='local'` while another local row
    /// exists is `Conflict` (the row itself never counts).
    pub async fn update_environment(
        &self,
        id: Uuid,
        name: Option<&str>,
        description: Option<Option<&str>>,
        driver: Option<&str>,
        status: Option<&str>,
        config: Option<&Value>,
        env_vars: Option<&Value>,
        metadata: Option<Option<&Value>>,
    ) -> StoreResult<EnvironmentRow> {
        let config_text = match config {
            Some(value) => Some(
                serde_json::to_string(value)
                    .map_err(|e| StoreError::InvalidData("config".to_owned(), e.to_string()))?,
            ),
            None => None,
        };
        let env_vars_text = match env_vars {
            Some(value) => Some(
                serde_json::to_string(value)
                    .map_err(|e| StoreError::InvalidData("env_vars".to_owned(), e.to_string()))?,
            ),
            None => None,
        };
        // `metadata` encoding needs the stored row (null-clear
        // writes `{}`), so it resolves after `current` loads.
        let stamp = fmt_time(now());
        let mut tx = self.pool.begin().await?;
        let existing = sqlx::query("SELECT * FROM environments WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("environment {id}")))?;
        let current = environment_from(&existing)?;
        let next_name = name
            .map(str::to_owned)
            .unwrap_or_else(|| current.name.clone());
        let next_description = match description {
            None => current.description.clone(),
            Some(None) => None,
            Some(Some(text)) => Some(text.to_owned()),
        };
        let next_metadata = match metadata {
            None => current.metadata.clone(),
            Some(None) => serde_json::json!({}),
            Some(Some(value)) => value.clone(),
        };
        let next_metadata_text = serde_json::to_string(&next_metadata)
            .map_err(|e| StoreError::InvalidData("metadata".to_owned(), e.to_string()))?;
        let next_driver = driver.unwrap_or(&current.driver);
        if next_name != current.name {
            let name_taken = sqlx::query_scalar::<_, i64>(
                "SELECT 1 FROM environments WHERE name = ? AND id != ? LIMIT 1",
            )
            .bind(&next_name)
            .bind(id.to_string())
            .fetch_optional(&mut *tx)
            .await?;
            if name_taken.is_some() {
                return Err(StoreError::Conflict(
                    "an environment with this name already exists".to_owned(),
                ));
            }
        }
        if next_driver == "local" {
            let other_local = sqlx::query_scalar::<_, i64>(
                "SELECT 1 FROM environments WHERE driver = 'local' AND id != ? LIMIT 1",
            )
            .bind(id.to_string())
            .fetch_optional(&mut *tx)
            .await?;
            if other_local.is_some() {
                return Err(StoreError::Conflict(
                    "A local environment already exists for this instance.".to_owned(),
                ));
            }
        }
        // Computed full-row write (null-clear semantics above);
        // unique backstops map through the same helper as create.
        let updated_rows = sqlx::query(
            "UPDATE environments SET \
                 name = ?, description = ?, driver = ?, status = ?, \
                 config_json = COALESCE(?, config_json), \
                 env_vars_json = COALESCE(?, env_vars_json), \
                 metadata_json = ?, updated_at = ? \
             WHERE id = ?",
        )
        .bind(&next_name)
        .bind(next_description.as_deref())
        .bind(next_driver)
        .bind(status.unwrap_or(&current.status))
        .bind(config_text.as_deref())
        .bind(env_vars_text.as_deref())
        .bind(&next_metadata_text)
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await;
        if let Err(err) = updated_rows {
            return Err(environment_unique_conflict(err));
        }
        let row = sqlx::query("SELECT * FROM environments WHERE id = ?")
            .bind(id.to_string())
            .fetch_one(&mut *tx)
            .await?;
        let updated = environment_from(&row)?;
        tx.commit().await?;
        Ok(updated)
    }

    pub async fn delete_environment(&self, id: Uuid) -> StoreResult<bool> {
        let result = sqlx::query("DELETE FROM environments WHERE id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    // -- instance settings (Phase 8 contract section 7, migration
    //    0017 singleton) -------------------------------------------

    /// The singleton settings row as
    /// `{defaultEnvironmentId, general, experimental}` (JSON
    /// columns parsed). A missing singleton row (migration 0017
    /// seeds it; a hand-deleted row is the only way absent) is
    /// re-seeded on read, never invented per call beyond that.
    pub async fn get_instance_settings(&self) -> StoreResult<Value> {
        let row = sqlx::query(
            "SELECT default_environment_id, general_json, experimental_json \
             FROM instance_settings WHERE singleton_key = 'default'",
        )
        .fetch_optional(&self.pool)
        .await?;
        let row = match row {
            Some(row) => row,
            None => {
                let stamp = fmt_time(now());
                sqlx::query(
                    "INSERT INTO instance_settings \
                         (id, singleton_key, default_environment_id, general_json, experimental_json, created_at, updated_at) \
                     VALUES (1, 'default', NULL, '{}', '{}', ?, ?) \
                     ON CONFLICT (singleton_key) DO NOTHING",
                )
                .bind(&stamp)
                .bind(&stamp)
                .execute(&self.pool)
                .await?;
                sqlx::query(
                    "SELECT default_environment_id, general_json, experimental_json \
                     FROM instance_settings WHERE singleton_key = 'default'",
                )
                .fetch_one(&self.pool)
                .await?
            }
        };
        Ok(serde_json::json!({
            "defaultEnvironmentId": opt_text(&row, "default_environment_id")?,
            "general": json_text(&row, "general_json")?,
            "experimental": json_text(&row, "experimental_json")?,
        }))
    }

    /// Upsert the singleton default environment (`None` clears).
    /// A `Some` id that names no environment row is `NotFound`;
    /// the handler gate is instance-admin (contract item 2, at
    /// the route layer — no route exposes this op this phase
    /// beyond the blast-radius read of the stored default).
    pub async fn set_instance_default_environment(
        &self,
        environment_id: Option<Uuid>,
    ) -> StoreResult<()> {
        if let Some(id) = environment_id
            && self.get_environment(id).await?.is_none()
        {
            return Err(StoreError::NotFound(format!("environment {id}")));
        }
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO instance_settings \
                 (id, singleton_key, default_environment_id, general_json, experimental_json, created_at, updated_at) \
             VALUES (1, 'default', ?, '{}', '{}', ?, ?) \
             ON CONFLICT (singleton_key) DO UPDATE SET \
                 default_environment_id = excluded.default_environment_id, \
                 updated_at = excluded.updated_at",
        )
        .bind(environment_id.map(|id| id.to_string()))
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // -- plugin configs (Phase 7 contract section 7.2, migration 0013) ---

    pub async fn get_plugin_config(
        &self,
        plugin_id: &str,
        company_id: Uuid,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT config_json FROM plugin_configs \
             WHERE plugin_id = ? AND company_id = ?",
        )
        .bind(plugin_id)
        .bind(company_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(json_text(&row, "config_json")?)),
            None => Ok(None),
        }
    }

    pub async fn set_plugin_config(
        &self,
        plugin_id: &str,
        company_id: Uuid,
        config: &Value,
    ) -> StoreResult<()> {
        let stamp = fmt_time(now());
        let encoded = serde_json::to_string(config)
            .map_err(|e| StoreError::InvalidData("config".to_owned(), e.to_string()))?;
        let company_text = company_id.to_string();
        // Single atomic upsert (Phase 8 contract section 6.3):
        // the prior SELECT-then-INSERT raced on concurrent
        // first-writes (both saw no row, both inserted, loser
        // surfaced a unique-violation error). `created_at` is
        // insert-only; conflict updates config + `updated_at`.
        sqlx::query(
            "INSERT INTO plugin_configs \
                 (plugin_id, company_id, config_json, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?) \
             ON CONFLICT (plugin_id, company_id) DO UPDATE SET \
                 config_json = excluded.config_json, \
                 updated_at = excluded.updated_at",
        )
        .bind(plugin_id)
        .bind(&company_text)
        .bind(&encoded)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // -- workspace preferences (Phase 7 contract section 8.1, migration
    //    0012) ----------------------------------------------------------
    //
    // Instance-wide per-user row (no company scope). `None` means
    // "not supplied": on update the stored value is kept (so the
    // timezone cannot be cleared through this op — pinned shape);
    // on insert the defaults are coordinator=true/classic=false,
    // time_zone=NULL. `classic` always mirrors `!coordinator`.

    pub async fn get_workspace_preference(
        &self,
        user_id: Uuid,
    ) -> StoreResult<Option<WorkspacePreferenceRow>> {
        let row = sqlx::query("SELECT * FROM user_workspace_preferences WHERE user_id = ?")
            .bind(user_id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => Ok(Some(workspace_preference_from(&row)?)),
            None => Ok(None),
        }
    }

    pub async fn set_workspace_preference(
        &self,
        user_id: Uuid,
        coordinator: Option<bool>,
        time_zone: Option<String>,
    ) -> StoreResult<WorkspacePreferenceRow> {
        let stamp = fmt_time(now());
        let user_text = user_id.to_string();
        let mut tx = self.pool.begin().await?;
        let existing = sqlx::query("SELECT * FROM user_workspace_preferences WHERE user_id = ?")
            .bind(&user_text)
            .fetch_optional(&mut *tx)
            .await?;
        let row_id = match existing {
            Some(row) => {
                let current = workspace_preference_from(&row)?;
                let coordinator_next = coordinator.unwrap_or(current.coordinator_workspace_enabled);
                let classic_next = !coordinator_next;
                let time_zone_next = time_zone.or(current.time_zone);
                sqlx::query(
                    "UPDATE user_workspace_preferences SET \
                         coordinator_workspace_enabled = ?, \
                         classic_workspace_enabled = ?, \
                         time_zone = ?, updated_at = ? \
                     WHERE user_id = ?",
                )
                .bind(i64::from(coordinator_next))
                .bind(i64::from(classic_next))
                .bind(time_zone_next)
                .bind(&stamp)
                .bind(&user_text)
                .execute(&mut *tx)
                .await?;
                current.id
            }
            None => {
                let coordinator_next = coordinator.unwrap_or(true);
                let classic_next = !coordinator_next;
                let id = new_id();
                sqlx::query(
                    "INSERT INTO user_workspace_preferences \
                         (id, user_id, coordinator_workspace_enabled, classic_workspace_enabled, time_zone, created_at, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(id.to_string())
                .bind(&user_text)
                .bind(i64::from(coordinator_next))
                .bind(i64::from(classic_next))
                .bind(time_zone)
                .bind(&stamp)
                .bind(&stamp)
                .execute(&mut *tx)
                .await?;
                id
            }
        };
        let row = sqlx::query("SELECT * FROM user_workspace_preferences WHERE id = ?")
            .bind(row_id.to_string())
            .fetch_one(&mut *tx)
            .await?;
        let saved = workspace_preference_from(&row)?;
        tx.commit().await?;
        Ok(saved)
    }

    // -- plugin state (Phase 5 contract section 6A) ---------------------------

    pub async fn get_plugin_state(
        &self,
        plugin_id: &str,
        scope_kind: &str,
        scope_id: Option<&str>,
        namespace: &str,
        state_key: &str,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT value_json FROM plugin_state \
             WHERE plugin_id = ? AND scope_kind = ? \
               AND coalesce(scope_id, '') = coalesce(?, '') \
               AND namespace = ? AND state_key = ?",
        )
        .bind(plugin_id)
        .bind(scope_kind)
        .bind(scope_id)
        .bind(namespace)
        .bind(state_key)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(json_text(&row, "value_json")?)),
            None => Ok(None),
        }
    }

    pub async fn set_plugin_state(
        &self,
        plugin_id: &str,
        scope_kind: &str,
        scope_id: Option<&str>,
        namespace: &str,
        state_key: &str,
        value: &Value,
    ) -> StoreResult<()> {
        let stamp = fmt_time(now());
        let encoded = serde_json::to_string(value)
            .map_err(|e| StoreError::InvalidData("value".to_owned(), e.to_string()))?;
        let mut tx = self.pool.begin().await?;
        let existing = sqlx::query_scalar::<_, i64>(
            "SELECT 1 FROM plugin_state \
             WHERE plugin_id = ? AND scope_kind = ? \
               AND coalesce(scope_id, '') = coalesce(?, '') \
               AND namespace = ? AND state_key = ?",
        )
        .bind(plugin_id)
        .bind(scope_kind)
        .bind(scope_id)
        .bind(namespace)
        .bind(state_key)
        .fetch_optional(&mut *tx)
        .await?;
        if existing.is_some() {
            sqlx::query(
                "UPDATE plugin_state SET value_json = ?, updated_at = ? \
                 WHERE plugin_id = ? AND scope_kind = ? \
                   AND coalesce(scope_id, '') = coalesce(?, '') \
                   AND namespace = ? AND state_key = ?",
            )
            .bind(&encoded)
            .bind(&stamp)
            .bind(plugin_id)
            .bind(scope_kind)
            .bind(scope_id)
            .bind(namespace)
            .bind(state_key)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query(
                "INSERT INTO plugin_state (plugin_id, scope_kind, scope_id, namespace, state_key, value_json, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(plugin_id)
            .bind(scope_kind)
            .bind(scope_id)
            .bind(namespace)
            .bind(state_key)
            .bind(&encoded)
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn delete_plugin_state(
        &self,
        plugin_id: &str,
        scope_kind: &str,
        scope_id: Option<&str>,
        namespace: &str,
        state_key: &str,
    ) -> StoreResult<()> {
        sqlx::query(
            "DELETE FROM plugin_state \
             WHERE plugin_id = ? AND scope_kind = ? \
               AND coalesce(scope_id, '') = coalesce(?, '') \
               AND namespace = ? AND state_key = ?",
        )
        .bind(plugin_id)
        .bind(scope_kind)
        .bind(scope_id)
        .bind(namespace)
        .bind(state_key)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // -- plugin entities (Phase 5 contract section 6B) ------------------------

    pub async fn upsert_plugin_entity(
        &self,
        plugin_id: &str,
        company_id: Option<Uuid>,
        entity_type: &str,
        scope_kind: &str,
        scope_id: Option<&str>,
        external_id: Option<&str>,
        title: Option<&str>,
        status: Option<&str>,
        data: &Value,
    ) -> StoreResult<PluginEntityRow> {
        let stamp = fmt_time(now());
        let encoded = serde_json::to_string(data)
            .map_err(|e| StoreError::InvalidData("data".to_owned(), e.to_string()))?;
        let company_text = company_id.map(|id| id.to_string());
        let mut tx = self.pool.begin().await?;
        let existing = sqlx::query(
            "SELECT * FROM plugin_entities \
             WHERE coalesce(company_id, '') = coalesce(?, '') \
               AND plugin_id = ? AND entity_type = ? \
               AND coalesce(external_id, '') = coalesce(?, '')",
        )
        .bind(company_text.as_deref())
        .bind(plugin_id)
        .bind(entity_type)
        .bind(external_id)
        .fetch_optional(&mut *tx)
        .await?;
        let id = match existing {
            Some(row) => {
                let existing_id = text(&row, "id")?;
                sqlx::query(
                    "UPDATE plugin_entities \
                     SET scope_kind = ?, scope_id = ?, title = ?, status = ?, \
                         data_json = ?, updated_at = ? \
                     WHERE id = ?",
                )
                .bind(scope_kind)
                .bind(scope_id)
                .bind(title)
                .bind(status)
                .bind(&encoded)
                .bind(&stamp)
                .bind(&existing_id)
                .execute(&mut *tx)
                .await?;
                existing_id
            }
            None => {
                let id = new_id().to_string();
                sqlx::query(
                    "INSERT INTO plugin_entities (id, plugin_id, company_id, entity_type, scope_kind, scope_id, external_id, title, status, data_json, created_at, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&id)
                .bind(plugin_id)
                .bind(company_text.as_deref())
                .bind(entity_type)
                .bind(scope_kind)
                .bind(scope_id)
                .bind(external_id)
                .bind(title)
                .bind(status)
                .bind(&encoded)
                .bind(&stamp)
                .bind(&stamp)
                .execute(&mut *tx)
                .await?;
                id
            }
        };
        let row = sqlx::query("SELECT * FROM plugin_entities WHERE id = ?")
            .bind(&id)
            .fetch_one(&mut *tx)
            .await?;
        let entity = plugin_entity_from(&row)?;
        tx.commit().await?;
        Ok(entity)
    }

    pub async fn list_plugin_entities(
        &self,
        plugin_id: &str,
        company_id: Option<Uuid>,
        scope_kind: Option<&str>,
        scope_id: Option<&str>,
        entity_type: Option<&str>,
        external_id: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> StoreResult<Vec<PluginEntityRow>> {
        // Company filter (Phase 8 contract section 6.4):
        // `Some` reads only that company's rows; `None` reads
        // instance rows only (company_id IS NULL), never
        // another company's rows.
        let company_text = company_id.map(|id| id.to_string());
        let rows = sqlx::query(
            "SELECT * FROM plugin_entities \
             WHERE plugin_id = ? \
               AND ((? IS NULL AND company_id IS NULL) OR company_id = ?) \
               AND (? IS NULL OR scope_kind = ?) \
               AND (? IS NULL OR scope_id = ?) \
               AND (? IS NULL OR entity_type = ?) \
               AND (? IS NULL OR external_id = ?) \
             ORDER BY created_at, id \
             LIMIT ? OFFSET ?",
        )
        .bind(plugin_id)
        .bind(company_text.as_deref())
        .bind(company_text.as_deref())
        .bind(scope_kind)
        .bind(scope_kind)
        .bind(scope_id)
        .bind(scope_id)
        .bind(entity_type)
        .bind(entity_type)
        .bind(external_id)
        .bind(external_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(plugin_entity_from).collect()
    }

    /// Seed one lifecycle inbox row (Phase 8 contract section
    /// 6.5). The core-domain producer is deferred; this op is
    /// the tests/seeding surface only, never a worker-callable
    /// method.
    pub async fn insert_plugin_lifecycle(
        &self,
        plugin_id: &str,
        company_id: Uuid,
        kind: &str,
        payload: &Value,
    ) -> StoreResult<Uuid> {
        let id = Uuid::new_v4();
        let encoded = serde_json::to_string(payload)
            .map_err(|e| StoreError::InvalidData("payload".to_owned(), e.to_string()))?;
        sqlx::query(
            "INSERT INTO plugin_lifecycle_inbox \
                 (id, plugin_id, company_id, kind, payload_json, acked_at, created_at) \
             VALUES (?, ?, ?, ?, ?, NULL, ?)",
        )
        .bind(id.to_string())
        .bind(plugin_id)
        .bind(company_id.to_string())
        .bind(kind)
        .bind(&encoded)
        .bind(fmt_time(now()))
        .execute(&self.pool)
        .await?;
        Ok(id)
    }

    /// Lifecycle inbox rows for one plugin + company, oldest
    /// first (Phase 8 contract section 6.5). Empty inbox
    /// honestly returns an empty vec.
    pub async fn list_plugin_lifecycle(
        &self,
        plugin_id: &str,
        company_id: Uuid,
    ) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT * FROM plugin_lifecycle_inbox \
             WHERE plugin_id = ? AND company_id = ? \
             ORDER BY created_at, id",
        )
        .bind(plugin_id)
        .bind(company_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(serde_json::json!({
                    "id": text(row, "id")?,
                    "pluginId": text(row, "plugin_id")?,
                    "companyId": text(row, "company_id")?,
                    "kind": text(row, "kind")?,
                    "payload": json_text(row, "payload_json")?,
                    "ackedAt": opt_text(row, "acked_at")?,
                    "createdAt": text(row, "created_at")?,
                }))
            })
            .collect()
    }

    /// Stamp one inbox row acknowledged. `false` means no row
    /// for this plugin + company + id exists (unknown); an
    /// already-acked known row reports `true` (idempotent ack).
    pub async fn acknowledge_plugin_lifecycle(
        &self,
        plugin_id: &str,
        company_id: Uuid,
        inbox_id: Uuid,
    ) -> StoreResult<bool> {
        let updated = sqlx::query(
            "UPDATE plugin_lifecycle_inbox SET acked_at = ? \
             WHERE id = ? AND plugin_id = ? AND company_id = ? AND acked_at IS NULL",
        )
        .bind(fmt_time(now()))
        .bind(inbox_id.to_string())
        .bind(plugin_id)
        .bind(company_id.to_string())
        .execute(&self.pool)
        .await?;
        if updated.rows_affected() > 0 {
            return Ok(true);
        }
        let existing = sqlx::query_scalar::<_, i64>(
            "SELECT 1 FROM plugin_lifecycle_inbox \
             WHERE id = ? AND plugin_id = ? AND company_id = ?",
        )
        .bind(inbox_id.to_string())
        .bind(plugin_id)
        .bind(company_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        Ok(existing.is_some())
    }
}

/// One plugin-entity registry row (Phase 5 contract section 6B).
/// Timestamps are the store's canonical RFC3339 TEXT stamps.
#[derive(Debug, Clone)]
pub struct PluginEntityRow {
    pub id: Uuid,
    pub plugin_id: String,
    pub company_id: Option<Uuid>,
    pub entity_type: String,
    pub scope_kind: String,
    pub scope_id: Option<String>,
    pub external_id: Option<String>,
    pub title: Option<String>,
    pub status: Option<String>,
    pub data: Value,
    pub created_at: String,
    pub updated_at: String,
}

fn plugin_entity_from(row: &sqlx::any::AnyRow) -> StoreResult<PluginEntityRow> {
    Ok(PluginEntityRow {
        id: parse_uuid("id", &text(row, "id")?)?,
        plugin_id: text(row, "plugin_id")?,
        company_id: opt_uuid(row, "company_id")?,
        entity_type: text(row, "entity_type")?,
        scope_kind: text(row, "scope_kind")?,
        scope_id: opt_text(row, "scope_id")?,
        external_id: opt_text(row, "external_id")?,
        title: opt_text(row, "title")?,
        status: opt_text(row, "status")?,
        data: json_text(row, "data_json")?,
        created_at: text(row, "created_at")?,
        updated_at: text(row, "updated_at")?,
    })
}

/// One approval-comment row (Phase 7 contract section 6.1).
/// `author_user_id` is TEXT including the local-board sentinel.
#[derive(Debug, Clone)]
pub struct ApprovalCommentRow {
    pub id: Uuid,
    pub approval_id: Uuid,
    pub author_agent_id: Option<Uuid>,
    pub author_user_id: Option<String>,
    pub body: String,
    pub created_at: String,
}

fn approval_comment_from(row: &sqlx::any::AnyRow) -> StoreResult<ApprovalCommentRow> {
    Ok(ApprovalCommentRow {
        id: parse_uuid("id", &text(row, "id")?)?,
        approval_id: parse_uuid("approval_id", &text(row, "approval_id")?)?,
        author_agent_id: opt_uuid(row, "author_agent_id")?,
        author_user_id: opt_text(row, "author_user_id")?,
        body: text(row, "body")?,
        created_at: text(row, "created_at")?,
    })
}

fn company_skill_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "key": text(row, "key")?,
        "slug": text(row, "slug")?,
        "name": text(row, "name")?,
        "description": opt_text(row, "description")?,
        "markdown": text(row, "markdown")?,
        "categories": json_text(row, "categories_json")?,
        "sharingScope": text(row, "sharing_scope")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

/// Compact execution-workspace projection (Phase 8 contract
/// section 3.4 read tier, mirroring upstream
/// `compactIssueExecutionWorkspace` minus `deliveryState`/`config`,
/// which have no columns in the minimal mirror). `runtimeServices`
/// is present only when the caller included services.
fn execution_workspace_value(
    row: &sqlx::any::AnyRow,
    runtime_services: Option<Vec<Value>>,
) -> StoreResult<Value> {
    let mut value = serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "projectId": opt_text(row, "project_id")?,
        "projectWorkspaceId": opt_text(row, "project_workspace_id")?,
        "sourceIssueId": opt_text(row, "source_issue_id")?,
        "mode": text(row, "mode")?,
        "strategyType": text(row, "strategy_type")?,
        "name": text(row, "name")?,
        "status": text(row, "status")?,
        "cwd": opt_text(row, "cwd")?,
        "repoUrl": opt_text(row, "repo_url")?,
        "baseRef": opt_text(row, "base_ref")?,
        "branchName": opt_text(row, "branch_name")?,
        "providerType": text(row, "provider_type")?,
        "providerRef": opt_text(row, "provider_ref")?,
        "derivedFromExecutionWorkspaceId": opt_text(row, "derived_from_execution_workspace_id")?,
        "lastUsedAt": opt_text(row, "last_used_at")?,
        "openedAt": opt_text(row, "opened_at")?,
        "closedAt": opt_text(row, "closed_at")?,
        "cleanupEligibleAt": opt_text(row, "cleanup_eligible_at")?,
        "cleanupReason": opt_text(row, "cleanup_reason")?,
        "metadata": opt_json(row, "metadata_json")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    });
    if let Some(services) = runtime_services
        && let Some(object) = value.as_object_mut()
    {
        object.insert("runtimeServices".to_owned(), Value::Array(services));
    }
    Ok(value)
}

/// Compact runtime-service projection (mirrors upstream
/// `compactIssueRuntimeService`). Server-private fields
/// (`stop_policy`, `exposure_handle`, `backend_url`) are stored
/// but never projected.
fn workspace_runtime_service_value(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "projectId": opt_text(row, "project_id")?,
        "projectWorkspaceId": opt_text(row, "project_workspace_id")?,
        "executionWorkspaceId": opt_text(row, "execution_workspace_id")?,
        "issueId": opt_text(row, "issue_id")?,
        "scopeType": text(row, "scope_type")?,
        "scopeId": opt_text(row, "scope_id")?,
        "serviceName": text(row, "service_name")?,
        "status": text(row, "status")?,
        "lifecycle": text(row, "lifecycle")?,
        "reuseKey": opt_text(row, "reuse_key")?,
        "command": opt_text(row, "command")?,
        "cwd": opt_text(row, "cwd")?,
        "port": opt_int(row, "port")?,
        "url": opt_text(row, "url")?,
        "provider": text(row, "provider")?,
        "providerRef": opt_text(row, "provider_ref")?,
        "ownerAgentId": opt_text(row, "owner_agent_id")?,
        "startedByRunId": opt_text(row, "started_by_run_id")?,
        "lastUsedAt": opt_text(row, "last_used_at")?,
        "startedAt": opt_text(row, "started_at")?,
        "stoppedAt": opt_text(row, "stopped_at")?,
        "healthStatus": text(row, "health_status")?,
        "exposure": opt_json(row, "exposure_json")?,
        "configIndex": opt_int(row, "config_index")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn interaction_value(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "issueId": text(row, "issue_id")?,
        "kind": text(row, "kind")?,
        "status": text(row, "status")?,
        "continuationPolicy": text(row, "continuation_policy")?,
        "requestedResolverPolicy": text(row, "requested_resolver_policy")?,
        "effectiveResolverPolicy": text(row, "effective_resolver_policy")?,
        "resolverPolicyProvenance": text(row, "resolver_policy_provenance")?,
        "effectiveResolverPolicySource": text(row, "effective_resolver_policy_source")?,
        "idempotencyKey": opt_text(row, "idempotency_key")?,
        "originCommentIds": json_text(row, "origin_comment_ids")?,
        "sourceCommentId": opt_text(row, "source_comment_id")?,
        "sourceRunId": opt_text(row, "source_run_id")?,
        "title": opt_text(row, "title")?,
        "summary": opt_text(row, "summary")?,
        "createdByAgentId": opt_text(row, "created_by_agent_id")?,
        "addresseeAgentId": opt_text(row, "addressee_agent_id")?,
        "addresseeUserId": opt_text(row, "addressee_user_id")?,
        "createdByUserId": opt_text(row, "created_by_user_id")?,
        "resolvedByAgentId": opt_text(row, "resolved_by_agent_id")?,
        "resolvedByRunId": opt_text(row, "resolved_by_run_id")?,
        "resolvedByUserId": opt_text(row, "resolved_by_user_id")?,
        "payload": json_text(row, "payload")?,
        "result": opt_json(row, "result")?,
        "resolvedAt": opt_text(row, "resolved_at")?,
        "dismissedAt": opt_text(row, "dismissed_at")?,
        "dismissedByUserId": opt_text(row, "dismissed_by_user_id")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

/// One environment registry row (Phase 7 contract section 6.1).
/// Timestamps are the store's canonical RFC3339 TEXT stamps;
/// stored JSON parses strictly (`InvalidJson` on bad text).
#[derive(Debug, Clone)]
pub struct EnvironmentRow {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub driver: String,
    pub status: String,
    pub config: Value,
    pub env_vars: Value,
    pub metadata: Value,
    pub created_at: String,
    pub updated_at: String,
}

fn environment_from(row: &sqlx::any::AnyRow) -> StoreResult<EnvironmentRow> {
    Ok(EnvironmentRow {
        id: parse_uuid("id", &text(row, "id")?)?,
        name: text(row, "name")?,
        description: opt_text(row, "description")?,
        driver: text(row, "driver")?,
        status: text(row, "status")?,
        config: json_text(row, "config_json")?,
        env_vars: json_text(row, "env_vars_json")?,
        metadata: json_text(row, "metadata_json")?,
        created_at: text(row, "created_at")?,
        updated_at: text(row, "updated_at")?,
    })
}

/// One user-workspace-preference row (Phase 7 contract section 8.1).
/// Instance-wide per-user (no company scope; the path company is
/// audit context only at the route layer).
#[derive(Debug, Clone)]
pub struct WorkspacePreferenceRow {
    pub id: Uuid,
    pub user_id: Uuid,
    pub coordinator_workspace_enabled: bool,
    pub classic_workspace_enabled: bool,
    pub time_zone: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

fn workspace_preference_from(row: &sqlx::any::AnyRow) -> StoreResult<WorkspacePreferenceRow> {
    Ok(WorkspacePreferenceRow {
        id: parse_uuid("id", &text(row, "id")?)?,
        user_id: parse_uuid("user_id", &text(row, "user_id")?)?,
        coordinator_workspace_enabled: int(row, "coordinator_workspace_enabled")? != 0,
        classic_workspace_enabled: int(row, "classic_workspace_enabled")? != 0,
        time_zone: opt_text(row, "time_zone")?,
        created_at: text(row, "created_at")?,
        updated_at: text(row, "updated_at")?,
    })
}

fn run_from(row: &sqlx::any::AnyRow) -> StoreResult<HeartbeatRun> {
    Ok(HeartbeatRun {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        agent_id: parse_uuid("agent_id", &text(row, "agent_id")?)?,
        issue_id: opt_uuid(row, "issue_id")?,
        invocation_source: text(row, "invocation_source")?,
        status: status("status", &text(row, "status")?)?,
        started_at: opt_time(row, "started_at")?,
        finished_at: opt_time(row, "finished_at")?,
        error: opt_text(row, "error")?,
        exit_code: opt_int(row, "exit_code")?.map(|v| v as i32),
        usage_json: opt_json(row, "usage_json")?,
        result_json: opt_json(row, "result_json")?,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}
