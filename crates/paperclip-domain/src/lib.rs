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

pub mod appearance;
pub mod redaction;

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

/// RFC 3339 string (de)serialization for `OffsetDateTime` fields.
///
/// Bare `time` serde emits arrays; upstream wire JSON uses RFC 3339
/// strings. Every timestamp field in this crate goes through here.
pub mod rfc3339 {
    use serde::{Deserialize, Deserializer, Serializer};
    use time::OffsetDateTime;
    use time::format_description::well_known::Rfc3339;

    pub fn serialize<S>(value: &OffsetDateTime, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&value.format(&Rfc3339).map_err(serde::ser::Error::custom)?)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<OffsetDateTime, D::Error>
    where
        D: Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        OffsetDateTime::parse(&text, &Rfc3339).map_err(serde::de::Error::custom)
    }

    pub fn serialize_opt<S>(
        value: &Option<OffsetDateTime>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match value {
            Some(inner) => serialize(inner, serializer),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize_opt<'de, D>(deserializer: D) -> Result<Option<OffsetDateTime>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let text = Option::<String>::deserialize(deserializer)?;
        match text {
            Some(raw) => OffsetDateTime::parse(&raw, &Rfc3339)
                .map(Some)
                .map_err(serde::de::Error::custom),
            None => Ok(None),
        }
    }
}

/// `spentMonthlyCents` wire conversion: storage is integer 10^-7-cent
/// units; the wire field (upstream `numeric(24,7)` cents) carries cents.
pub mod spent_wire {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(sub_cents: &i64, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_f64(*sub_cents as f64 / 10_000_000.0)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<i64, D::Error>
    where
        D: Deserializer<'de>,
    {
        let cents = f64::deserialize(deserializer)?;
        Ok((cents * 10_000_000.0).round() as i64)
    }
}

/// `#[serde(with = "rfc3339_opt")]` target for `Option<OffsetDateTime>`.
pub mod rfc3339_opt {
    use serde::{Deserializer, Serializer};
    use time::OffsetDateTime;

    pub fn serialize<S>(value: &Option<OffsetDateTime>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        super::rfc3339::serialize_opt(value, serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<OffsetDateTime>, D::Error>
    where
        D: Deserializer<'de>,
    {
        super::rfc3339::deserialize_opt(deserializer)
    }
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
    "acpx_local",
];

/// An agent adapter type: a built-in name or a registered extension name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AdapterType(String);

impl Serialize for AdapterType {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for AdapterType {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

impl AdapterType {
    pub fn new(value: impl Into<String>) -> Result<Self, DomainError> {
        let value = value.into();
        // Grammar: lowercase letter, then [a-z0-9_-], max 64 chars. No
        // trimming, no shell metacharacters — this string selects code.
        let valid = !value.is_empty()
            && value.len() <= 64
            && value.chars().next().is_some_and(|c| c.is_ascii_lowercase())
            && value
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
        if !valid {
            return Err(DomainError::InvalidValue {
                kind: "AdapterType",
                value,
                expected: "adapter type matching [a-z][a-z0-9_-]{0,63}".to_owned(),
            });
        }
        Ok(Self(value))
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
pub fn format_issue_identifier(prefix: &str, number: i64) -> Result<String, DomainError> {
    let valid_prefix = !prefix.is_empty()
        && prefix
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_uppercase())
        && prefix
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
    if !valid_prefix || number < 1 {
        return Err(DomainError::InvalidIssueIdentifier(format!(
            "{prefix}-{number}"
        )));
    }
    Ok(format!("{prefix}-{number}"))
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
            .next()
            .is_some_and(|c| c.is_ascii_uppercase())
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
    // saturating_mul: limits above ~9.2e11 cents saturate instead of
    // overflowing; no real budget approaches that (upstream int4 cents).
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
    #[serde(rename = "spentMonthlyCents", with = "spent_wire")]
    pub spent_sub_cents: i64,
    /// Whether new-agent hires need board approval first.
    #[serde(default)]
    pub require_board_approval_for_new_agents: bool,
    #[serde(with = "rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "rfc3339")]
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
    #[serde(default)]
    pub appearance: appearance::Appearance,
    /// Where the picture for that is.
    #[serde(default)]
    pub avatar_url: String,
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
    #[serde(rename = "spentMonthlyCents", with = "spent_wire")]
    pub spent_sub_cents: i64,
    #[serde(default, with = "rfc3339_opt")]
    pub last_heartbeat_at: Option<OffsetDateTime>,
    #[serde(with = "rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "rfc3339")]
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
    #[serde(with = "rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "rfc3339")]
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
    /// `open` or `private`.
    #[serde(default)]
    pub visibility: String,
    pub status: ProjectStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_agent_id: Option<Uuid>,
    #[serde(with = "rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "rfc3339")]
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
    /// `open` or `private`.
    #[serde(default)]
    pub visibility: String,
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
    #[serde(default, skip_serializing_if = "Option::is_none", with = "rfc3339_opt")]
    pub started_at: Option<OffsetDateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "rfc3339_opt")]
    pub completed_at: Option<OffsetDateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "rfc3339_opt")]
    pub cancelled_at: Option<OffsetDateTime>,
    /// Server-derived low-trust stamp (`issues.source_trust`,
    /// migration 0044); `None` (explicit `null` on the wire)
    /// when unstamped — board/internal creators and pre-0044
    /// rows. Always emitted (upstream parity, Z18-1).
    #[serde(default)]
    pub source_trust: Option<serde_json::Value>,
    /// Conversation identity/session substrate (migration
    /// 0044): no writer stamps these yet (conversation
    /// creators are deferred loud), so they stay `None`/`0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_agent_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_boundary_comment_id: Option<Uuid>,
    #[serde(default)]
    pub conversation_session_generation: i64,
    #[serde(with = "rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "rfc3339")]
    pub updated_at: OffsetDateTime,
}

impl Issue {
    /// Whether `agent_id` may atomically check out this issue right now:
    /// the issue is assigned to that agent, not terminal, and no other
    /// run holds a checkout or execution lock. The store re-checks the
    /// same predicate inside its conditional UPDATE; this pure predicate
    /// exists so services and tests share one definition.
    pub fn may_checkout_by(&self, agent_id: Uuid) -> bool {
        // Upstream heartbeat checkout admits backlog/todo/blocked (and
        // in_progress re-entry under lock checks); in_review, done, and
        // cancelled are never checkable.
        matches!(
            self.status,
            IssueStatus::Backlog
                | IssueStatus::Todo
                | IssueStatus::Blocked
                | IssueStatus::InProgress
        ) && self.assignee_agent_id == Some(agent_id)
            && self.assignee_user_id.is_none()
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
    #[serde(default, skip_serializing_if = "Option::is_none", with = "rfc3339_opt")]
    pub started_at: Option<OffsetDateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "rfc3339_opt")]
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
    /// Run-identity step 3 (D36): decided person and active
    /// identity-context pointer, as stamped on heartbeat_runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responsible_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_identity_context_id: Option<String>,
    #[serde(with = "rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "rfc3339")]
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
    #[serde(default, skip_serializing_if = "Option::is_none", with = "rfc3339_opt")]
    pub decided_at: Option<OffsetDateTime>,
    #[serde(default = "default_json_object")]
    pub payload: serde_json::Value,
    #[serde(with = "rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "rfc3339")]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<Uuid>,
    /// Idempotency key: replaying the same key returns the first row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    pub status: CostStatus,
    /// Charge in 10^-7-cent units; integer-exact, never float money.
    pub amount_sub_cents: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Breakdown dimensions (Phase 9 contract section 8.3): persisted
    /// by `record_cost` into the pre-existing `cost_events` columns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub biller: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responsible_user_id: Option<String>,
    #[serde(default)]
    pub input_tokens: i64,
    #[serde(default)]
    pub cached_input_tokens: i64,
    #[serde(default)]
    pub output_tokens: i64,
    #[serde(with = "rfc3339")]
    pub occurred_at: OffsetDateTime,
    #[serde(with = "rfc3339")]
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
