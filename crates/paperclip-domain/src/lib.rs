//! Paperclip control-plane domain vocabulary.
//!
//! Values mirror upstream `packages/shared/src/constants.ts` exactly
//! (verified 2026-12-09 against paperclip `master`): same status strings,
//! same adapter types, same approval and run vocabularies. The Rust port
//! keeps the wire vocabulary stable so existing clients, agents, and the
//! React UI keep working against either server.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

/// Errors produced while parsing domain vocabulary.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DomainError {
    /// A string did not match any known value of a status vocabulary.
    #[error("invalid {kind} value {value:?}; expected one of: {expected}")]
    InvalidValue {
        kind: &'static str,
        value: String,
        expected: String,
    },
    /// An issue identifier did not match `{PREFIX}-{number}`.
    #[error("invalid issue identifier {0:?}; expected PREFIX-number, e.g. PAP-12")]
    InvalidIssueIdentifier(String),
}

macro_rules! string_enum {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            $( $(#[$vmeta:meta])* $variant:ident = $value:literal ),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name {
            $( $(#[$vmeta])* $variant ),+
        }

        impl $name {
            /// Every value in this vocabulary, in upstream declaration order.
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            /// The upstream wire string for this value.
            pub const fn as_str(self) -> &'static str {
                match self { $( $name::$variant => $value ),+ }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = DomainError;

            fn from_str(value: &str) -> Result<Self, DomainError> {
                match value {
                    $( $value => Ok($name::$variant), )+
                    _ => Err(DomainError::InvalidValue {
                        kind: stringify!($name),
                        value: value.to_owned(),
                        expected: Self::ALL
                            .iter()
                            .map(|v| v.as_str())
                            .collect::<Vec<_>>()
                            .join(", "),
                    }),
                }
            }
        }
    };
}

string_enum! {
    /// Company lifecycle (`COMPANY_STATUSES` upstream).
    pub enum CompanyStatus {
        Active = "active",
        Paused = "paused",
        Archived = "archived",
    }
}

string_enum! {
    /// Agent runtime status (`AGENT_STATUSES` upstream).
    pub enum AgentStatus {
        Active = "active",
        Paused = "paused",
        Idle = "idle",
        Running = "running",
        Error = "error",
        PendingApproval = "pending_approval",
        Terminated = "terminated",
    }
}

string_enum! {
    /// Agent roles (`AGENT_ROLES` upstream).
    pub enum AgentRole {
        Ceo = "ceo",
        Cto = "cto",
        Cmo = "cmo",
        Cfo = "cfo",
        Security = "security",
        Engineer = "engineer",
        Designer = "designer",
        Pm = "pm",
        Qa = "qa",
        Devops = "devops",
        Researcher = "researcher",
        General = "general",
    }
}

string_enum! {
    /// Task (issue) status (`ISSUE_STATUSES` upstream). Single-assignee,
    /// atomic-checkout semantics hang off this vocabulary.
    pub enum IssueStatus {
        Backlog = "backlog",
        Todo = "todo",
        InProgress = "in_progress",
        InReview = "in_review",
        Done = "done",
        Blocked = "blocked",
        Cancelled = "cancelled",
    }
}

impl IssueStatus {
    /// Terminal statuses release any assignee claim in upstream semantics:
    /// done and cancelled issues never run again.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Cancelled)
    }
}

string_enum! {
    /// Task priority (`ISSUE_PRIORITIES` upstream).
    pub enum IssuePriority {
        Critical = "critical",
        High = "high",
        Medium = "medium",
        Low = "low",
    }
}

string_enum! {
    /// Goal level (`GOAL_LEVELS` upstream); goals nest company→team→agent→task.
    pub enum GoalLevel {
        Company = "company",
        Team = "team",
        Agent = "agent",
        Task = "task",
    }
}

string_enum! {
    /// Goal status (`GOAL_STATUSES` upstream).
    pub enum GoalStatus {
        Planned = "planned",
        Active = "active",
        Achieved = "achieved",
        Cancelled = "cancelled",
    }
}

string_enum! {
    /// Project status (`PROJECT_STATUSES` upstream).
    pub enum ProjectStatus {
        Backlog = "backlog",
        Planned = "planned",
        InProgress = "in_progress",
        Completed = "completed",
        Cancelled = "cancelled",
    }
}

string_enum! {
    /// Approval kind (`APPROVAL_TYPES` upstream).
    pub enum ApprovalType {
        HireAgent = "hire_agent",
        ApproveCeoStrategy = "approve_ceo_strategy",
        BudgetOverrideRequired = "budget_override_required",
        RequestBoardApproval = "request_board_approval",
    }
}

string_enum! {
    /// Approval status (`APPROVAL_STATUSES` upstream).
    pub enum ApprovalStatus {
        Pending = "pending",
        RevisionRequested = "revision_requested",
        Approved = "approved",
        Rejected = "rejected",
        Cancelled = "cancelled",
    }
}

string_enum! {
    /// One heartbeat execution (`HEARTBEAT_RUN_STATUSES` upstream).
    pub enum HeartbeatRunStatus {
        Queued = "queued",
        ScheduledRetry = "scheduled_retry",
        Running = "running",
        Succeeded = "succeeded",
        Interrupted = "interrupted",
        Failed = "failed",
        Cancelled = "cancelled",
        TimedOut = "timed_out",
    }
}

string_enum! {
    /// Wake request intake (`WAKEUP_REQUEST_STATUSES` upstream).
    pub enum WakeupRequestStatus {
        Queued = "queued",
        DeferredIssueExecution = "deferred_issue_execution",
        Claimed = "claimed",
        Coalesced = "coalesced",
        Skipped = "skipped",
        Completed = "completed",
        Failed = "failed",
        Cancelled = "cancelled",
    }
}

string_enum! {
    /// Routine lifecycle (`ROUTINE_STATUSES` upstream).
    pub enum RoutineStatus {
        Active = "active",
        Paused = "paused",
        Archived = "archived",
    }
}

string_enum! {
    /// Cost record provenance (`COST_STATUSES` upstream).
    pub enum CostStatus {
        Reported = "reported",
        Estimated = "estimated",
        Unpriced = "unpriced",
    }
}

/// Built-in adapter types (`AGENT_ADAPTER_TYPES` upstream). External
/// adapters may register additional non-empty types at runtime upstream;
/// the Rust port keeps the same open-string policy in
/// [`AdapterType::is_known`].
pub const BUILT_IN_ADAPTER_TYPES: &[&str] = &[
    "process",
    "http",
    "claude_local",
    "codex_local",
    "paperclip_runner",
    "cursor_cloud",
    "gemini_local",
    "grok_local",
    "hermes_gateway",
    "hermes_local",
    "kimi_local",
    "opencode_local",
    "pi_local",
    "cursor",
    "openclaw_gateway",
];

/// An agent adapter type: a built-in name or a registered extension name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AdapterType(pub String);

impl AdapterType {
    pub fn new(value: impl Into<String>) -> Result<Self, DomainError> {
        let value = value.into();
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err(DomainError::InvalidValue {
                kind: "AdapterType",
                value,
                expected: "a non-empty adapter type name".to_owned(),
            });
        }
        Ok(Self(trimmed.to_owned()))
    }

    pub fn is_known(&self) -> bool {
        BUILT_IN_ADAPTER_TYPES.contains(&self.0.as_str())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AdapterType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for AdapterType {
    type Err = DomainError;

    fn from_str(value: &str) -> Result<Self, DomainError> {
        Self::new(value)
    }
}

/// Default keys per company when none is configured upstream (`PAP`).
pub const DEFAULT_ISSUE_PREFIX: &str = "PAP";

/// Format the human issue identifier from a company prefix and the
/// per-company issue counter, e.g. `PAP-12`.
pub fn format_issue_identifier(prefix: &str, number: i64) -> String {
    format!("{}-{}", prefix.trim(), number)
}

/// Parse an issue identifier back into `(prefix, number)`.
/// The prefix must be non-empty uppercase-or-digit text; the number must
/// be a positive integer. Anything else is rejected, never guessed.
pub fn parse_issue_identifier(value: &str) -> Result<(String, i64), DomainError> {
    let invalid = || DomainError::InvalidIssueIdentifier(value.to_owned());
    let (prefix, digits) = value.split_once('-').ok_or_else(invalid)?;
    if prefix.is_empty()
        || !prefix
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        return Err(invalid());
    }
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return Err(invalid());
    }
    let number: i64 = digits.parse().map_err(|_| invalid())?;
    if number <= 0 {
        return Err(invalid());
    }
    Ok((prefix.to_owned(), number))
}

/// Sub-cent units per cent: upstream money is `numeric(24, 7)`.
pub const SUB_CENTS_PER_CENT: i64 = 10_000_000;

/// Whether spend has reached a monthly budget limit. Budgets are stored
/// as integer cents upstream (`budget_monthly_cents`, `0` means no budget
/// axis is enforced for that owner); spend accumulates in 10^-7-cent units to
/// match upstream `numeric(24, 7)` precision without floats.
#[must_use]
pub fn budget_exceeded(limit_cents: i64, spent_sub_cents: i64) -> bool {
    limit_cents > 0 && spent_sub_cents >= limit_cents.saturating_mul(SUB_CENTS_PER_CENT)
}

/// A company: the tenancy boundary every other entity is scoped to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Company {
    pub id: Uuid,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub status: CompanyStatus,
    /// Human-readable issue prefix, unique per company upstream.
    pub issue_prefix: String,
    /// Monotonic per-company issue counter backing `identifier`.
    pub issue_counter: i64,
    /// Monthly budget in whole cents; `0` disables the budget axis.
    pub budget_monthly_cents: i64,
    /// Sub-cent units per cent: upstream money is `numeric(24, 7)`.
    #[serde(rename = "spentMonthlyCents")]
    pub spent_sub_cents: i64,
    /// Whether new-agent hires need board approval first.
    #[serde(default)]
    pub require_board_approval_for_new_agents: bool,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

/// An agent employee in a company org chart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Agent {
    pub id: Uuid,
    pub company_id: Uuid,
    pub name: String,
    pub role: AgentRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub status: AgentStatus,
    /// Manager in the org chart, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reports_to: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<String>,
    pub adapter_type: AdapterType,
    /// Adapter-specific JSON configuration (command, cwd, env, model...).
    #[serde(default = "default_json_object")]
    pub adapter_config: serde_json::Value,
    /// Runtime JSON configuration (heartbeat cadence, timeouts...).
    #[serde(default = "default_json_object")]
    pub runtime_config: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_environment_id: Option<Uuid>,
    pub budget_monthly_cents: i64,
    #[serde(rename = "spentMonthlyCents")]
    pub spent_sub_cents: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_heartbeat_at: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

fn default_json_object() -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::new())
}

/// A goal in the company goal tree (`parent_id` nests the levels).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Goal {
    pub id: Uuid,
    pub company_id: Uuid,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub level: GoalLevel,
    pub status: GoalStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_agent_id: Option<Uuid>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

/// A project under a goal, owning workspaces and issues.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub id: Uuid,
    pub company_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_id: Option<Uuid>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub status: ProjectStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_agent_id: Option<Uuid>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

/// A task. Single-assignee with atomic checkout: exactly one run may hold
/// `checkout_run_id` at a time, enforced by a conditional UPDATE in the
/// store, never by read-then-write in application code.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Issue {
    pub id: Uuid,
    pub company_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<Uuid>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub status: IssueStatus,
    pub priority: IssuePriority,
    /// Exactly one assignee: an agent or a human user, never both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee_agent_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee_user_id: Option<String>,
    /// Run currently holding the atomic checkout, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_run_id: Option<Uuid>,
    /// Run currently executing the issue, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_run_id: Option<Uuid>,
    /// Human identifier (`PAP-12`), assigned from the company counter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identifier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_number: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<OffsetDateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<OffsetDateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancelled_at: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

impl Issue {
    /// Whether `agent_id` may atomically check out this issue right now:
    /// the issue is assigned to that agent, not terminal, and no other
    /// run holds a checkout or execution lock. The store re-checks the
    /// same predicate inside its conditional UPDATE; this pure predicate
    /// exists so services and tests share one definition.
    pub fn may_checkout_by(&self, agent_id: Uuid) -> bool {
        self.assignee_agent_id == Some(agent_id)
            && self.assignee_user_id.is_none()
            && !self.status.is_terminal()
            && self.checkout_run_id.is_none()
            && self.execution_run_id.is_none()
    }

    /// Whether the issue is currently locked by any active run.
    pub fn is_locked(&self) -> bool {
        self.checkout_run_id.is_some() || self.execution_run_id.is_some()
    }
}

/// One heartbeat execution of an agent, optionally scoped to one issue.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeartbeatRun {
    pub id: Uuid,
    pub company_id: Uuid,
    pub agent_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_id: Option<Uuid>,
    pub invocation_source: String,
    pub status: HeartbeatRunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<OffsetDateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<OffsetDateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Provider-reported usage JSON, settled after execution finishes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_json: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_json: Option<serde_json::Value>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

impl HeartbeatRun {
    /// Active runs still hold their issue checkout.
    pub const fn is_active(&self) -> bool {
        matches!(
            self.status,
            HeartbeatRunStatus::Queued
                | HeartbeatRunStatus::ScheduledRetry
                | HeartbeatRunStatus::Running
        )
    }
}

/// A governance approval gate (hire, strategy, budget override...).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Approval {
    pub id: Uuid,
    pub company_id: Uuid,
    #[serde(rename = "type")]
    pub approval_type: ApprovalType,
    pub status: ApprovalStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by_agent_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<OffsetDateTime>,
    #[serde(default = "default_json_object")]
    pub payload: serde_json::Value,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

/// One reported or estimated cost charge against a company/agent/project.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CostEvent {
    pub id: Uuid,
    pub company_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_run_id: Option<Uuid>,
    pub status: CostStatus,
    /// Charge in 10^-7-cent units; integer-exact, never float money.
    pub amount_sub_cents: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub occurred_at: OffsetDateTime,
    pub created_at: OffsetDateTime,
}

/// Generate a fresh version-7 (time-ordered) identifier for new rows.
/// Time ordering keeps primary-key inserts append-local in both SQLite
/// and Postgres B-trees; the wire type stays a plain UUID string.
pub fn new_id() -> Uuid {
    Uuid::now_v7()
}

/// Current UTC time for row stamps.
pub fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}
