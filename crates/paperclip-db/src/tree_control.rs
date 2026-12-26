//! Company-scoped issue tree control and heartbeat admission.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::str::FromStr;
use std::sync::OnceLock;
use std::time::Duration;

use paperclip_domain::{HeartbeatRun, HeartbeatRunStatus, Issue, IssueStatus, new_id, now};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::any::AnyRow;
use sqlx::{Any, AnyConnection, Transaction};
use uuid::Uuid;

use super::resource_visibility::{ReadScope, readable_issue_ids_on};
use super::{
    RunSettlement, Store, StoreError, StoreResult, WakeupInput, fmt_time, int, opt_int, opt_json,
    opt_text, opt_uuid, parse_uuid, text,
};

pub const ISSUE_PAUSED: &str = "issue_paused";
/// `error_code` of a run stopped because it may not read its task.
pub const ISSUE_ACCESS_LOST: &str = "issue_access_lost";
const ACCESS_LOST_REASON: &str =
    "Cancelled because the agent, or the person it works for, can no longer open this task";
const PAUSE_CANCEL_REASON: &str = "Cancelled because issue is held by an active subtree pause hold";
const TREE_CANCEL_REASON: &str = "Cancelled by a board operator's subtree cancel";
const DECISION_CANCEL_REASON: &str = "Cancelled by a signed issue-tree decision";
const ISSUE_CANCEL_REASON: &str = "Cancelled because the issue was set to cancelled";
const WAKE_DEFERRED_ACTION: &str = "issue.tree_hold_wakeup_deferred";
const RESUME_REASON: &str = "issue_tree_resumed";
const RESTORE_REASON: &str = "issue_tree_restored";

pub const EXECUTION_LEASE_DURATION: Duration = Duration::from_secs(60);
const CLEAR_EXECUTION_LEASE: &str = "UPDATE heartbeat_runs SET tree_executor_boot_id = NULL, tree_executor_lease_until = NULL, \
     tree_executor_scope = NULL, tree_executor_group = NULL, tree_executor_group_start_time = NULL \
     WHERE company_id = ? AND id = ?";

fn execution_boot_id() -> &'static str {
    static BOOT_ID: OnceLock<String> = OnceLock::new();
    BOOT_ID.get_or_init(|| Uuid::new_v4().to_string())
}

/// Tree routes supply the authenticated board identity. Instance
/// administrators can read every issue in the authorized company.
pub struct TreeControlActor {
    pub user_id: String,
    pub instance_admin: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TreeMode {
    Pause,
    Resume,
    Cancel,
    Restore,
}

impl TreeMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Cancel => "cancel",
            Self::Restore => "restore",
        }
    }
}

impl FromStr for TreeMode {
    type Err = StoreError;

    fn from_str(value: &str) -> StoreResult<Self> {
        match value {
            "pause" => Ok(Self::Pause),
            "resume" => Ok(Self::Resume),
            "cancel" => Ok(Self::Cancel),
            "restore" => Ok(Self::Restore),
            _ => Err(StoreError::InvalidData(
                "tree hold mode".into(),
                value.into(),
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseStrategy {
    #[default]
    Manual,
    AfterActiveRunsFinish,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReleasePolicy {
    #[serde(default)]
    pub strategy: ReleaseStrategy,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldStatus {
    Active,
    Released,
}

impl HoldStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Released => "released",
        }
    }
}

impl FromStr for HoldStatus {
    type Err = StoreError;

    fn from_str(value: &str) -> StoreResult<Self> {
        match value {
            "active" => Ok(Self::Active),
            "released" => Ok(Self::Released),
            _ => Err(StoreError::InvalidData(
                "tree hold status".into(),
                value.into(),
            )),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct HoldOptions {
    pub reason: Option<String>,
    pub release_policy: Option<ReleasePolicy>,
    pub metadata: Option<serde_json::Map<String, Value>>,
}

impl HoldOptions {
    fn wake_agents(&self) -> bool {
        self.metadata
            .as_ref()
            .and_then(|data| data.get("wakeAgents"))
            == Some(&Value::Bool(true))
    }

    fn require_supported_policy(&self) -> StoreResult<()> {
        if self
            .release_policy
            .as_ref()
            .is_some_and(|p| p.strategy != ReleaseStrategy::Manual)
        {
            return Err(StoreError::TreeControlInvalid(
                "Automatic tree hold release requires a completion scheduler unavailable in this deployment".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TreePauseGate {
    pub hold_id: Uuid,
    pub root_issue_id: Uuid,
    pub issue_id: Uuid,
    pub is_root: bool,
    pub mode: TreeMode,
    pub reason: Option<String>,
    pub release_policy: Option<ReleasePolicy>,
}

impl fmt::Display for TreePauseGate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Issue {} is paused by subtree hold {}",
            self.issue_id, self.hold_id
        )
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TreeHold {
    pub id: Uuid,
    pub company_id: Uuid,
    pub root_issue_id: Uuid,
    pub mode: TreeMode,
    pub status: HoldStatus,
    pub reason: Option<String>,
    pub release_policy: Option<ReleasePolicy>,
    pub created_by_actor_type: String,
    pub created_by_agent_id: Option<Uuid>,
    pub created_by_user_id: Option<String>,
    pub created_by_run_id: Option<Uuid>,
    pub released_at: Option<String>,
    pub released_by_actor_type: Option<String>,
    pub released_by_agent_id: Option<Uuid>,
    pub released_by_user_id: Option<String>,
    pub released_by_run_id: Option<Uuid>,
    pub release_reason: Option<String>,
    pub release_metadata: Option<Value>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub members: Option<Vec<HoldMember>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HoldMember {
    pub id: Uuid,
    pub company_id: Uuid,
    pub hold_id: Uuid,
    pub issue_id: Uuid,
    pub parent_issue_id: Option<Uuid>,
    pub depth: i64,
    pub issue_identifier: Option<String>,
    pub issue_title: String,
    pub issue_status: IssueStatus,
    pub assignee_agent_id: Option<Uuid>,
    pub assignee_user_id: Option<String>,
    pub active_run_id: Option<Uuid>,
    pub active_run_status: Option<HeartbeatRunStatus>,
    pub skipped: bool,
    pub skip_reason: Option<&'static str>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewRun {
    pub id: Uuid,
    pub issue_id: Uuid,
    pub agent_id: Uuid,
    pub status: HeartbeatRunStatus,
    pub started_at: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewIssue {
    pub id: Uuid,
    pub identifier: Option<String>,
    pub title: String,
    pub status: IssueStatus,
    pub parent_id: Option<Uuid>,
    pub depth: i64,
    pub assignee_agent_id: Option<Uuid>,
    pub assignee_user_id: Option<String>,
    pub active_run: Option<PreviewRun>,
    pub active_hold_ids: Vec<Uuid>,
    pub action: TreeMode,
    pub skipped: bool,
    pub skip_reason: Option<&'static str>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewAgent {
    pub agent_id: Uuid,
    pub issue_count: usize,
    pub active_run_count: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewWarning {
    pub code: &'static str,
    pub message: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub issue_ids: Vec<Uuid>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewTotals {
    pub total_issues: usize,
    pub affected_issues: usize,
    pub skipped_issues: usize,
    pub active_runs: usize,
    pub queued_runs: usize,
    pub affected_agents: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TreePreview {
    pub company_id: Uuid,
    pub root_issue_id: Uuid,
    pub mode: TreeMode,
    pub generated_at: String,
    pub release_policy: ReleasePolicy,
    pub totals: PreviewTotals,
    pub counts_by_status: BTreeMap<&'static str, usize>,
    pub issues: Vec<PreviewIssue>,
    pub skipped_issues: Vec<PreviewIssue>,
    pub active_runs: Vec<PreviewRun>,
    pub affected_agents: Vec<PreviewAgent>,
    pub warnings: Vec<PreviewWarning>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TreeHoldCreated {
    pub hold: TreeHold,
    pub preview: TreePreview,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resumed_pause_hold_ids: Option<Vec<Uuid>>,
    #[serde(skip)]
    pub interrupted_run_ids: Vec<Uuid>,
}

struct TreeIssue {
    id: Uuid,
    parent_id: Option<Uuid>,
    identifier: Option<String>,
    title: String,
    status: IssueStatus,
    depth: i64,
    assignee_agent_id: Option<Uuid>,
    assignee_user_id: Option<String>,
    conversation_agent_id: Option<Uuid>,
}

fn read_policy(row: &AnyRow) -> StoreResult<Option<ReleasePolicy>> {
    opt_json(row, "release_policy")?
        .map(|value| {
            serde_json::from_value(value)
                .map_err(|err| StoreError::InvalidJson("release_policy".into(), err.to_string()))
        })
        .transpose()
}

fn policy_json(policy: &ReleasePolicy) -> StoreResult<String> {
    serde_json::to_string(policy)
        .map_err(|err| StoreError::InvalidJson("release_policy".into(), err.to_string()))
}

fn hold_from(row: &AnyRow) -> StoreResult<TreeHold> {
    Ok(TreeHold {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        root_issue_id: parse_uuid("root_issue_id", &text(row, "root_issue_id")?)?,
        mode: text(row, "mode")?.parse()?,
        status: text(row, "status")?.parse()?,
        reason: opt_text(row, "reason")?,
        release_policy: read_policy(row)?,
        created_by_actor_type: text(row, "created_by_actor_type")?,
        created_by_agent_id: opt_uuid(row, "created_by_agent_id")?,
        created_by_user_id: opt_text(row, "created_by_user_id")?,
        created_by_run_id: opt_uuid(row, "created_by_run_id")?,
        released_at: opt_text(row, "released_at")?,
        released_by_actor_type: opt_text(row, "released_by_actor_type")?,
        released_by_agent_id: opt_uuid(row, "released_by_agent_id")?,
        released_by_user_id: opt_text(row, "released_by_user_id")?,
        released_by_run_id: opt_uuid(row, "released_by_run_id")?,
        release_reason: opt_text(row, "release_reason")?,
        release_metadata: opt_json(row, "release_metadata")?,
        created_at: text(row, "created_at")?,
        updated_at: text(row, "updated_at")?,
        members: None,
    })
}

fn member_from(row: &AnyRow) -> StoreResult<HoldMember> {
    let reason = opt_text(row, "skip_reason")?;
    Ok(HoldMember {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        hold_id: parse_uuid("hold_id", &text(row, "hold_id")?)?,
        issue_id: parse_uuid("issue_id", &text(row, "issue_id")?)?,
        parent_issue_id: opt_uuid(row, "parent_issue_id")?,
        depth: int(row, "depth")?,
        issue_identifier: opt_text(row, "issue_identifier")?,
        issue_title: text(row, "issue_title")?,
        issue_status: issue_status(&text(row, "issue_status")?)?,
        assignee_agent_id: opt_uuid(row, "assignee_agent_id")?,
        assignee_user_id: opt_text(row, "assignee_user_id")?,
        active_run_id: opt_uuid(row, "active_run_id")?,
        active_run_status: opt_text(row, "active_run_status")?
            .as_deref()
            .map(run_status)
            .transpose()?,
        skipped: int(row, "skipped")? != 0,
        skip_reason: match reason.as_deref() {
            None => None,
            Some("changed_after_cancel") => Some("changed_after_cancel"),
            Some("not_cancelled") => Some("not_cancelled"),
            Some("not_cancelled_by_tree_control") => Some("not_cancelled_by_tree_control"),
            Some("terminal_status") => Some("terminal_status"),
            Some("already_held") => Some("already_held"),
            Some("not_held") => Some("not_held"),
            Some(raw) => return Err(StoreError::InvalidData("skip_reason".into(), raw.into())),
        },
        created_at: text(row, "created_at")?,
    })
}

fn issue_status(value: &str) -> StoreResult<IssueStatus> {
    value
        .parse()
        .map_err(|_| StoreError::InvalidData("issue_status".into(), value.into()))
}

fn run_status(value: &str) -> StoreResult<HeartbeatRunStatus> {
    value
        .parse()
        .map_err(|_| StoreError::InvalidData("run status".into(), value.into()))
}

fn resume_executable(status: IssueStatus) -> bool {
    matches!(
        status,
        IssueStatus::Todo | IssueStatus::InProgress | IssueStatus::InReview
    )
}

fn json_id(payload: &Value, key: &str) -> Option<Uuid> {
    payload.get(key)?.as_str()?.trim().parse().ok()
}

fn json_issue_id(payload: &Value) -> Option<Uuid> {
    json_id(payload, "issueId").or_else(|| json_id(payload, "taskId"))
}

// UNION on just the id terminates cycles at any depth. Scope both the seed and
// every edge. Build depth in memory so a cycle cannot make a (node,depth)
// pair unique forever.
macro_rules! subtree_query {
    ($tail:literal) => {
        concat!(
            "WITH RECURSIVE subtree(id) AS ( \
                SELECT id FROM issues WHERE company_id = ? AND id = ? \
                UNION SELECT i.id FROM issues i JOIN subtree s ON i.parent_id = s.id \
                WHERE i.company_id = ? \
            ) ",
            $tail,
        )
    };
}

async fn tree_issues(
    conn: &mut AnyConnection,
    company_id: Uuid,
    root: Uuid,
) -> StoreResult<Vec<TreeIssue>> {
    let query = subtree_query!(
        "SELECT i.id, p.id AS parent_id, i.identifier, i.title, i.status, a.id AS assignee_agent_id, \
         i.assignee_user_id, i.conversation_agent_id \
         FROM issues i JOIN subtree s ON i.id = s.id \
         LEFT JOIN issues p ON p.id = i.parent_id AND p.company_id = i.company_id \
         LEFT JOIN agents a ON a.id = i.assignee_agent_id AND a.company_id = i.company_id \
         ORDER BY i.created_at, i.id"
    );
    let rows = sqlx::query(query)
        .bind(company_id.to_string())
        .bind(root.to_string())
        .bind(company_id.to_string())
        .fetch_all(conn)
        .await?;
    let mut issues = HashMap::with_capacity(rows.len());
    let mut children: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for row in rows {
        let id = parse_uuid("id", &text(&row, "id")?)?;
        let parent_id = opt_uuid(&row, "parent_id")?;
        if let Some(parent) = parent_id {
            children.entry(parent).or_default().push(id);
        }
        issues.insert(
            id,
            TreeIssue {
                id,
                parent_id,
                identifier: opt_text(&row, "identifier")?,
                title: text(&row, "title")?,
                status: issue_status(&text(&row, "status")?)?,
                depth: 0,
                assignee_agent_id: opt_uuid(&row, "assignee_agent_id")?,
                assignee_user_id: opt_text(&row, "assignee_user_id")?,
                conversation_agent_id: opt_uuid(&row, "conversation_agent_id")?,
            },
        );
    }
    if !issues.contains_key(&root) {
        return Err(StoreError::NotFound("Root issue not found".into()));
    }
    let mut ordered = Vec::with_capacity(issues.len());
    let mut frontier = VecDeque::from([(root, 0)]);
    while let Some((id, depth)) = frontier.pop_front() {
        if let Some(mut issue) = issues.remove(&id) {
            issue.depth = depth;
            ordered.push(issue);
            if let Some(children) = children.remove(&id) {
                frontier.extend(children.into_iter().map(|child| (child, depth + 1)));
            }
        }
    }
    Ok(ordered)
}

// Paths are slash-delimited UUIDs. Stop at the first repeat even if
// the cycle does not include the starting issue. The CROSS JOIN keeps
// the chain on the outside of SQLite's indexed hold lookup.
macro_rules! pause_ancestry_sql {
    ($tail:literal) => {
        concat!("WITH RECURSIVE chain(id, parent_id, depth, path) AS ( \
       SELECT id, parent_id, 0, '/' || id || '/' FROM issues WHERE company_id = ? AND id = ? \
         AND EXISTS (SELECT 1 FROM issue_tree_holds WHERE company_id = ? AND mode = 'pause' AND status = 'active') \
       UNION ALL SELECT i.id, i.parent_id, c.depth + 1, c.path || i.id || '/' \
       FROM issues i JOIN chain c ON i.id = c.parent_id \
       WHERE i.company_id = ? AND c.path NOT LIKE '%/' || i.id || '/%' \
     ) \
     SELECT h.root_issue_id, h.id AS hold_id, h.reason, h.release_policy \
     FROM chain c CROSS JOIN issue_tree_holds h \
     WHERE h.company_id = ? AND h.root_issue_id = c.id \
     AND h.mode = 'pause' AND h.status = 'active' \
     ORDER BY c.depth, h.created_at DESC, h.id DESC", $tail)
    };
}

fn pause_ancestry(
    company_id: Uuid,
    issue_id: Uuid,
    limit: bool,
) -> sqlx::query::Query<'static, Any, sqlx::any::AnyArguments> {
    let query = if limit {
        // Only the nearest root and newest duplicate are needed for admission.
        pause_ancestry_sql!(" LIMIT 1")
    } else {
        pause_ancestry_sql!("")
    };
    sqlx::query(query)
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(company_id.to_string())
        .bind(company_id.to_string())
        .bind(company_id.to_string())
}

pub(super) async fn active_pause(
    conn: &mut AnyConnection,
    company_id: Uuid,
    issue_id: Uuid,
) -> StoreResult<Option<TreePauseGate>> {
    pause_ancestry(company_id, issue_id, true)
        .fetch_optional(conn)
        .await?
        .map(|row| {
            let root_issue_id = parse_uuid("root_issue_id", &text(&row, "root_issue_id")?)?;
            Ok(TreePauseGate {
                hold_id: parse_uuid("hold_id", &text(&row, "hold_id")?)?,
                root_issue_id,
                issue_id,
                is_root: root_issue_id == issue_id,
                mode: TreeMode::Pause,
                reason: opt_text(&row, "reason")?,
                release_policy: read_policy(&row)?,
            })
        })
        .transpose()
}

pub(super) fn interaction_comment(payload: &Value, issue_id: Uuid) -> Option<Uuid> {
    if json_issue_id(payload) != Some(issue_id) {
        return None;
    }
    let reason = payload
        .get("wakeReason")
        .or_else(|| payload.get("reason"))?
        .as_str()?;
    let source = payload.get("source")?.as_str()?;
    if !matches!(
        (reason.trim(), source.trim()),
        ("issue_commented", "issue.comment")
            | ("issue_reopened_via_comment", "issue.comment.reopen")
            | ("issue_comment_mentioned", "comment.mention")
    ) {
        return None;
    }
    let latest = payload
        .get("wakeCommentIds")
        .and_then(Value::as_array)
        .and_then(|ids| {
            ids.iter()
                .rev()
                .filter_map(Value::as_str)
                .find(|id| !id.trim().is_empty())
        })
        .or_else(|| {
            payload
                .get("wakeCommentId")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
        })
        .or_else(|| payload.get("commentId").and_then(Value::as_str))?;
    latest.trim().parse().ok()
}

pub(super) async fn verified_interaction(
    conn: &mut AnyConnection,
    company_id: Uuid,
    issue_id: Uuid,
    payload: &Value,
    actor_type: Option<&str>,
    actor_id: Option<&str>,
) -> StoreResult<bool> {
    Ok(
        verified_comment(conn, company_id, issue_id, payload, actor_type, actor_id)
            .await?
            .is_some(),
    )
}

/// Queue admission (W2-12): the verified board comment behind a
/// wake payload, when the actor and comment checks pass.
pub(super) async fn verified_queue_comment(
    conn: &mut AnyConnection,
    company_id: Uuid,
    issue_id: Uuid,
    payload: &Value,
    actor_type: Option<&str>,
    actor_id: Option<&str>,
) -> StoreResult<Option<VerifiedComment>> {
    verified_comment(conn, company_id, issue_id, payload, actor_type, actor_id).await
}

/// Queue admission (W2-12): true when the comment is the verified
/// anchor of a still-pending legacy wake (queued with its two-way
/// linked queued run, or deferred) that has no index row yet.
pub(super) async fn verified_legacy_queue_comment(
    conn: &mut AnyConnection,
    company_id: Uuid,
    comment_id: Uuid,
) -> StoreResult<bool> {
    let comment_row = sqlx::query(
        "SELECT issue_id FROM issue_comments          WHERE id = ? AND company_id = ? AND deleted_at IS NULL",
    )
    .bind(comment_id.to_string())
    .bind(company_id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(comment_row) = comment_row else {
        return Ok(false);
    };
    let issue_id = parse_uuid("issue_id", &text(&comment_row, "issue_id")?)?;
    let wakes = sqlx::query(
        "SELECT id, status, run_id, agent_id, payload,                 requested_by_actor_type AS atype,                 requested_by_actor_id AS aid          FROM agent_wakeup_requests          WHERE company_id = ? AND status IN ('queued', 'deferred_issue_execution')",
    )
    .bind(company_id.to_string())
    .fetch_all(&mut *conn)
    .await?;
    for wake in &wakes {
        let Some(payload_text) = opt_text(wake, "payload")? else {
            continue;
        };
        let Ok(payload) = serde_json::from_str::<Value>(&payload_text) else {
            continue;
        };
        if interaction_comment(&payload, issue_id) != Some(comment_id) {
            continue;
        }
        let verified = verified_interaction(
            conn,
            company_id,
            issue_id,
            &payload,
            opt_text(wake, "atype")?.as_deref(),
            opt_text(wake, "aid")?.as_deref(),
        )
        .await?;
        if !verified {
            continue;
        }
        if text(wake, "status")? == "deferred_issue_execution" {
            return Ok(true);
        }
        let Some(run_id) = opt_text(wake, "run_id")? else {
            continue;
        };
        let linked: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM heartbeat_runs              WHERE id = ? AND company_id = ? AND agent_id = ?                AND wakeup_request_id = ? AND status = 'queued'",
        )
        .bind(&run_id)
        .bind(company_id.to_string())
        .bind(text(wake, "agent_id")?)
        .bind(text(wake, "id")?)
        .fetch_one(&mut *conn)
        .await?;
        if linked > 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Clone, PartialEq, Eq)]
pub struct VerifiedComment {
    pub id: Uuid,
    pub body: String,
}

async fn verified_comment(
    conn: &mut AnyConnection,
    company_id: Uuid,
    issue_id: Uuid,
    payload: &Value,
    actor_type: Option<&str>,
    actor_id: Option<&str>,
) -> StoreResult<Option<VerifiedComment>> {
    let (Some("user" | "board"), Some(actor_id), Some(comment_id)) =
        (actor_type, actor_id, interaction_comment(payload, issue_id))
    else {
        return Ok(None);
    };
    let body = sqlx::query_scalar::<_, String>(
        "SELECT body FROM issue_comments WHERE company_id = ? AND issue_id = ? AND id = ? \
         AND author_user_id = ? AND author_agent_id IS NULL AND deleted_at IS NULL",
    )
    .bind(company_id.to_string())
    .bind(issue_id.to_string())
    .bind(comment_id.to_string())
    .bind(actor_id)
    .fetch_optional(conn)
    .await?;
    Ok(body.map(|body| VerifiedComment {
        id: comment_id,
        body,
    }))
}

pub(super) async fn run_issue_id(
    conn: &mut AnyConnection,
    run: &HeartbeatRun,
) -> StoreResult<Option<Uuid>> {
    if run.issue_id.is_some() {
        return Ok(run.issue_id);
    }
    let context = sqlx::query_scalar::<_, Option<String>>(
        "SELECT context_snapshot FROM heartbeat_runs WHERE id = ? AND company_id = ? AND scope_kind = 'issue'",
    )
    .bind(run.id.to_string())
    .bind(run.company_id.to_string())
    .fetch_optional(conn)
    .await?
    .flatten();
    context
        .map(|raw| {
            serde_json::from_str(&raw)
                .map(|payload| json_issue_id(&payload))
                .map_err(|err| StoreError::InvalidJson("context_snapshot".into(), err.to_string()))
        })
        .transpose()
        .map(Option::flatten)
}

pub(super) async fn is_tree_continuation(
    conn: &mut AnyConnection,
    run: &HeartbeatRun,
) -> StoreResult<bool> {
    Ok(sqlx::query_scalar::<_, String>(
        "SELECT w.id FROM heartbeat_runs r JOIN agent_wakeup_requests w ON w.id = r.wakeup_request_id \
           AND w.company_id = r.company_id AND w.agent_id = r.agent_id AND w.run_id = r.id \
         WHERE r.id = ? AND r.company_id = ? AND w.source = 'assignment' AND w.reason IN (?, ?)",
    )
    .bind(run.id.to_string())
    .bind(run.company_id.to_string())
    .bind(RESUME_REASON)
    .bind(RESTORE_REASON)
    .fetch_optional(conn)
    .await?
    .is_some())
}

/// What a run was asked for by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TaskNews {
    /// An answer to a card, or a decision that the agent asked for.
    Answer,
    /// The task was given to the agent.
    Given,
    /// Something else that happened to its task. All of these have to reach the
    /// agent also while the task is in review.
    Other,
    Nothing,
}

pub(super) async fn news_of_task(conn: &mut AnyConnection, run: Uuid) -> StoreResult<TaskNews> {
    let context: Option<String> =
        sqlx::query_scalar("SELECT context_snapshot FROM heartbeat_runs WHERE id = ?")
            .bind(run.to_string())
            .fetch_optional(conn)
            .await?
            .flatten();
    let context = context.and_then(|context| serde_json::from_str::<Value>(&context).ok());
    if let Some(context) = &context {
        let of = |name: &str| context.get(name).is_some_and(Value::is_string);
        if of("interactionId") {
            return Ok(TaskNews::Answer);
        }
        if of("decisionId") {
            // One that ended without anybody deciding is news, but no answer.
            let is_decided = context.get("outcome").is_none_or(|how| how == "decided");
            return Ok(match is_decided {
                true => TaskNews::Answer,
                false => TaskNews::Other,
            });
        }
    }
    let reason = context.as_ref().and_then(|context| {
        let reason = context.get("wakeReason").or_else(|| context.get("reason"));
        reason.and_then(Value::as_str)
    });
    let has_words = |context: &Value| {
        let words = context.get("wakeCommentIds").and_then(Value::as_array);
        words.is_some_and(|words| !words.is_empty())
    };
    if context.as_ref().is_some_and(has_words) {
        // Somebody spoke while it waited, and it is the only one to hear it.
        return Ok(TaskNews::Other);
    }
    if reason == Some("issue_assigned") {
        return Ok(TaskNews::Given);
    }
    let is_news = matches!(
        reason,
        Some(
            "issue_commented"
                | "issue_reopened_via_comment"
                | "issue_status_changed"
                | "issue_blockers_resolved"
                | "issue_children_completed"
                | "issue_continuation_needed"
                | "issue_monitor_due"
                | "issue_monitor_recovery"
                | "issue_monitor_recovery_issue"
                | "issue_unblock_requested"
                | "task_retry"
                | "task_watchdog_stopped_subtree"
                | "transient_failure_retry"
                | "max_turns_continuation_retry"
                | "server_restart_retry"
                | "provider_limit_retry"
                | "budget_resume_retry"
                | "budget_wait_retry"
        )
    );
    Ok(match is_news {
        true => TaskNews::Other,
        false => TaskNews::Nothing,
    })
}

pub(super) async fn run_pause_gate(
    conn: &mut AnyConnection,
    run: &HeartbeatRun,
    issue_id: Uuid,
) -> StoreResult<Option<TreePauseGate>> {
    let Some(gate) = active_pause(conn, run.company_id, issue_id).await? else {
        return Ok(None);
    };
    if verified_run_interaction(conn, run, issue_id)
        .await?
        .is_some()
    {
        Ok(None)
    } else {
        Ok(Some(gate))
    }
}

async fn verified_run_interaction(
    conn: &mut AnyConnection,
    run: &HeartbeatRun,
    issue_id: Uuid,
) -> StoreResult<Option<VerifiedComment>> {
    // Never trust the mutable run snapshot to identify who requested a wake.
    // Only the exact, same-company wake receipt linked in both directions can waive.
    if let Some(receipt) = sqlx::query(
        "SELECT w.requested_by_actor_type, w.requested_by_actor_id, w.payload \
         FROM heartbeat_runs r JOIN agent_wakeup_requests w ON w.id = r.wakeup_request_id \
           AND w.company_id = r.company_id AND w.agent_id = r.agent_id AND w.run_id = r.id \
         WHERE r.id = ? AND r.company_id = ? AND r.agent_id = ?",
    )
    .bind(run.id.to_string())
    .bind(run.company_id.to_string())
    .bind(run.agent_id.to_string())
    .fetch_optional(&mut *conn)
    .await?
        && let Some(payload) = opt_json(&receipt, "payload")?
    {
        return verified_comment(
            conn,
            run.company_id,
            issue_id,
            &payload,
            opt_text(&receipt, "requested_by_actor_type")?.as_deref(),
            opt_text(&receipt, "requested_by_actor_id")?.as_deref(),
        )
        .await;
    }
    Ok(None)
}

async fn audit(
    conn: &mut AnyConnection,
    company_id: Uuid,
    issue_id: Uuid,
    actor_type: &str,
    actor_id: &str,
    action: &str,
    details: &Value,
    stamp: &str,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO activity_log (id, company_id, actor_type, actor_id, action, entity_type, entity_id, details, created_at) \
         VALUES (?, ?, ?, ?, ?, 'issue', ?, ?, ?)",
    )
    .bind(new_id().to_string())
    .bind(company_id.to_string())
    .bind(actor_type)
    .bind(actor_id)
    .bind(action)
    .bind(issue_id.to_string())
    .bind(details.to_string())
    .bind(stamp)
    .execute(conn)
    .await?;
    Ok(())
}

pub(super) async fn record_deferred_wake(
    conn: &mut AnyConnection,
    request: &WakeupInput<'_>,
    gate: &TreePauseGate,
) -> StoreResult<()> {
    let stamp = fmt_time(now());
    let reason = request.payload.get("wakeReason").and_then(Value::as_str);
    sqlx::query(
        "INSERT INTO agent_wakeup_requests (id, company_id, agent_id, source, trigger_detail, reason, payload, \
         status, requested_by_actor_type, requested_by_actor_id, idempotency_key, requested_at, \
         finished_at, error, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, 'skipped', ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(new_id().to_string())
    .bind(request.company_id.to_string())
    .bind(request.agent_id.to_string())
    .bind(request.source)
    .bind(request.trigger_detail)
    .bind(reason)
    .bind(request.payload.to_string())
    .bind(request.actor_type)
    .bind(request.actor_id)
    .bind(request.idempotency_key)
    .bind(&stamp)
    .bind(&stamp)
    .bind(ISSUE_PAUSED)
    .bind(&stamp)
    .bind(&stamp)
    .execute(&mut *conn)
    .await?;
    audit(conn, request.company_id, gate.issue_id, "system", "system", WAKE_DEFERRED_ACTION, &json!({
        "holdId": gate.hold_id, "rootIssueId": gate.root_issue_id, "agentId": request.agent_id,
        "requestedReason": reason, "source": request.source, "triggerDetail": request.trigger_detail,
    }), &stamp).await
}

/// Work made under a pause: a run that never started, which lifting the
/// pause makes up for as for one it interrupted.
pub(super) async fn owe_run_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    agent_id: Uuid,
    issue_id: Uuid,
    gate: &TreePauseGate,
) -> StoreResult<()> {
    let stamp = fmt_time(now());
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, \
         error, error_code, tree_pause_hold_id, finished_at, created_at, updated_at) \
         VALUES (?, ?, ?, 'issue', ?, 'cancelled', ?, ?, ?, ?, ?, ?)",
    )
    .bind(new_id().to_string())
    .bind(company_id.to_string())
    .bind(agent_id.to_string())
    .bind(issue_id.to_string())
    .bind(PAUSE_CANCEL_REASON)
    .bind(ISSUE_PAUSED)
    .bind(gate.hold_id.to_string())
    .bind(&stamp)
    .bind(&stamp)
    .bind(&stamp)
    .execute(conn)
    .await?;
    Ok(())
}

impl Store {
    /// The same, once for each pause. `false` when the work goes on already.
    pub async fn owe_run(
        &self,
        company_id: Uuid,
        agent_id: Uuid,
        issue_id: Uuid,
        gate: &TreePauseGate,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_tree_write(company_id).await?;
        let now = active_pause(&mut tx, company_id, issue_id).await?;
        if now.is_none_or(|now| now.hold_id != gate.hold_id) {
            return Ok(false);
        }
        let owed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM heartbeat_runs WHERE company_id = ? AND agent_id = ? \
             AND issue_id = ? AND tree_pause_hold_id = ? AND tree_pause_resumed_at IS NULL",
        )
        .bind(company_id.to_string())
        .bind(agent_id.to_string())
        .bind(issue_id.to_string())
        .bind(gate.hold_id.to_string())
        .fetch_one(&mut *tx)
        .await?;
        if owed == 0 {
            owe_run_on(&mut tx, company_id, agent_id, issue_id, gate).await?;
        }
        tx.commit().await?;
        Ok(true)
    }
}

pub(super) async fn suppress_run(
    conn: &mut AnyConnection,
    run: &HeartbeatRun,
    gate: &TreePauseGate,
) -> StoreResult<()> {
    interrupt_run(
        conn,
        run.company_id,
        run.id,
        Some(gate.hold_id),
        PAUSE_CANCEL_REASON,
        Some(ISSUE_PAUSED),
        &fmt_time(now()),
    )
    .await?;
    audit(
        conn,
        run.company_id,
        gate.issue_id,
        "system",
        "system",
        "issue.tree_hold_run_interrupted",
        &json!({
            "holdId": gate.hold_id, "rootIssueId": gate.root_issue_id, "runId": run.id,
        }),
        &fmt_time(now()),
    )
    .await
}

/// Cancel a run whose agent, or the person it speaks for, may no longer
/// read its task, and give the task's locks back. The task's activity
/// notes it, without naming the person.
pub(super) async fn stop_run_without_access(
    conn: &mut AnyConnection,
    run: &HeartbeatRun,
    issue_id: Uuid,
) -> StoreResult<()> {
    let stamp = fmt_time(now());
    interrupt_run(
        conn,
        run.company_id,
        run.id,
        None,
        ACCESS_LOST_REASON,
        Some(ISSUE_ACCESS_LOST),
        &stamp,
    )
    .await?;
    audit(
        conn,
        run.company_id,
        issue_id,
        "system",
        "system",
        "issue.run_access_lost",
        &json!({ "runId": run.id }),
        &stamp,
    )
    .await
}

pub(super) async fn interrupt_run(
    conn: &mut AnyConnection,
    company_id: Uuid,
    run_id: Uuid,
    pause_id: Option<Uuid>,
    reason: &str,
    error_code: Option<&str>,
    stamp: &str,
) -> StoreResult<bool> {
    let outcome = sqlx::query(
        "UPDATE heartbeat_runs SET status = 'cancelled', error = ?, error_code = ?, tree_pause_hold_id = ?, \
         run_token_hash = NULL, run_token_expires_at = NULL, finished_at = ?, updated_at = ? \
         WHERE company_id = ? AND id = ? AND status IN ('queued', 'running', 'scheduled_retry')",
    )
    .bind(reason)
    .bind(error_code)
    .bind(pause_id.map(|id| id.to_string()))
    .bind(stamp)
    .bind(stamp)
    .bind(company_id.to_string())
    .bind(run_id.to_string())
    .execute(&mut *conn)
    .await?;
    if outcome.rows_affected() == 0 {
        return Ok(false);
    }
    clear_stopped_run_locks(conn, company_id, run_id, stamp).await?;
    sqlx::query(
        "UPDATE agent_wakeup_requests SET status = 'cancelled', finished_at = ?, error = ?, updated_at = ? \
         WHERE company_id = ? AND (run_id = ? OR id IN \
         (SELECT wakeup_request_id FROM heartbeat_runs WHERE company_id = ? AND id = ?)) \
         AND status IN ('queued', 'claimed', 'deferred_issue_execution')",
    )
    .bind(stamp)
    .bind(reason)
    .bind(stamp)
    .bind(company_id.to_string())
    .bind(run_id.to_string())
    .bind(company_id.to_string())
    .bind(run_id.to_string())
    .execute(conn)
    .await?;
    Ok(true)
}

pub(super) async fn clear_stopped_run_locks(
    conn: &mut AnyConnection,
    company_id: Uuid,
    run_id: Uuid,
    stamp: &str,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE issues SET checkout_run_id = NULL, execution_run_id = NULL, \
         tree_released_execution_run_id = NULL, execution_locked_at = NULL, updated_at = ? \
         WHERE id IN (SELECT id FROM issues WHERE company_id = ? AND checkout_run_id = ? \
                      UNION ALL SELECT id FROM issues WHERE company_id = ? AND execution_run_id = ? \
                      UNION ALL SELECT id FROM issues WHERE company_id = ? AND tree_released_execution_run_id = ?) \
           AND EXISTS (SELECT 1 FROM heartbeat_runs r WHERE r.id = ? AND r.company_id = ? \
                       AND r.status NOT IN ('queued', 'running', 'scheduled_retry') AND r.tree_executor_boot_id IS NULL)",
    )
    .bind(stamp)
    .bind(company_id.to_string())
    .bind(run_id.to_string())
    .bind(company_id.to_string())
    .bind(run_id.to_string())
    .bind(company_id.to_string())
    .bind(run_id.to_string())
    .bind(run_id.to_string())
    .bind(company_id.to_string())
    .execute(conn)
    .await?;
    Ok(())
}

/// Which start of the computer a scope is of.
fn boot_of(scope: &str) -> &str {
    scope.split('/').next().unwrap_or_default()
}

/// Whether an agent of this kind works in a process of this computer.
fn runs_here(adapter: &str) -> bool {
    adapter.ends_with("_local") || ["cursor", "process"].contains(&adapter)
}

#[cfg(target_os = "linux")]
fn process_scope() -> Option<String> {
    use std::fs::{read_link, read_to_string};

    // An ancestor namespace's procfs mount includes additional PID numbers.
    let status = read_to_string("/proc/self/status").ok()?;
    let namespace_pid = status
        .lines()
        .find_map(|line| line.strip_prefix("NSpid:"))?;
    if namespace_pid.trim() != std::process::id().to_string() {
        return None;
    }
    let boot = read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let namespace = read_link("/proc/self/ns/pid").ok()?;
    Some(format!("{}/{}", boot.trim(), namespace.to_str()?))
}

#[cfg(not(target_os = "linux"))]
fn process_scope() -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
fn process_group_leader(group: i64) -> Option<(bool, i64)> {
    let path = format!("/proc/{group}");
    if std::fs::read_link(format!("{path}/ns/pid")).ok()?
        != std::fs::read_link("/proc/self/ns/pid").ok()?
    {
        return None;
    }
    let stat = std::fs::read(format!("{path}/stat")).ok()?;
    let close = stat.iter().rposition(|&byte| byte == b')')?;
    let mut fields = std::str::from_utf8(&stat[close + 1..])
        .ok()?
        .split_whitespace();
    let alive = !matches!(fields.next()?, "Z" | "X" | "x");
    // The fields following comm start at 3 (state). Process group is 5,
    // and the process start time, in ticks since kernel boot, is 22.
    if fields.nth(1)?.parse::<i64>().ok()? != group {
        return None;
    }
    Some((alive, fields.nth(16)?.parse().ok()?))
}

#[cfg(not(target_os = "linux"))]
fn process_group_leader(_group: i64) -> Option<(bool, i64)> {
    None
}

async fn load_members(
    conn: &mut AnyConnection,
    company_id: Uuid,
    hold_id: Uuid,
) -> StoreResult<Vec<HoldMember>> {
    let rows = sqlx::query(
        "SELECT * FROM issue_tree_hold_members WHERE company_id = ? AND hold_id = ? ORDER BY depth, created_at, issue_id",
    )
    .bind(company_id.to_string())
    .bind(hold_id.to_string())
    .fetch_all(conn)
    .await?;
    rows.iter().map(member_from).collect()
}

async fn load_hold(
    conn: &mut AnyConnection,
    company_id: Uuid,
    hold_id: Uuid,
) -> StoreResult<TreeHold> {
    let row = sqlx::query("SELECT * FROM issue_tree_holds WHERE company_id = ? AND id = ?")
        .bind(company_id.to_string())
        .bind(hold_id.to_string())
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| StoreError::NotFound("Issue tree hold not found".into()))?;
    hold_from(&row)
}

async fn list_holds_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    root_id: Uuid,
    status: Option<HoldStatus>,
    mode: Option<TreeMode>,
) -> StoreResult<Vec<TreeHold>> {
    let status = status.map(HoldStatus::as_str);
    let mode = mode.map(TreeMode::as_str);
    let rows = sqlx::query(
        "SELECT * FROM issue_tree_holds WHERE company_id = ? AND root_issue_id = ? \
         AND (CAST(? AS TEXT) IS NULL OR status = ?) AND (CAST(? AS TEXT) IS NULL OR mode = ?) \
         ORDER BY created_at, id",
    )
    .bind(company_id.to_string())
    .bind(root_id.to_string())
    .bind(status)
    .bind(status)
    .bind(mode)
    .bind(mode)
    .fetch_all(conn)
    .await?;
    rows.iter().map(hold_from).collect()
}

async fn active_runs(
    conn: &mut AnyConnection,
    company_id: Uuid,
    issue_ids: &HashSet<Uuid>,
) -> StoreResult<Vec<PreviewRun>> {
    // Bind the exact issue set in one parameter, including large trees.
    let scope = if conn.backend_name() == "SQLite" {
        "SELECT value FROM json_each(?)"
    } else {
        "SELECT value FROM jsonb_array_elements_text(CAST(? AS jsonb))"
    };
    let query = format!(
        "WITH scope(id) AS ({scope}), scoped_issues AS ( \
             SELECT i.id, i.checkout_run_id, i.execution_run_id, i.tree_released_execution_run_id \
             FROM issues i JOIN scope s ON s.id = i.id WHERE i.company_id = ? \
         ), lock_owners(run_id, issue_id) AS ( \
             SELECT checkout_run_id, id FROM scoped_issues WHERE checkout_run_id IS NOT NULL \
             UNION ALL SELECT execution_run_id, id FROM scoped_issues WHERE execution_run_id IS NOT NULL \
             UNION ALL SELECT tree_released_execution_run_id, id FROM scoped_issues WHERE tree_released_execution_run_id IS NOT NULL \
         ) \
         SELECT r.id, r.agent_id, r.issue_id, r.context_snapshot, r.scope_kind, \
         r.status, r.started_at, r.created_at, \
         (SELECT MIN(o.issue_id) FROM lock_owners o WHERE o.run_id = r.id) AS locked_issue_id \
         FROM heartbeat_runs r WHERE r.company_id = ? \
         AND r.status IN ('queued', 'running', 'scheduled_retry') AND ( \
         r.issue_id IN (SELECT id FROM scoped_issues) \
         OR r.id IN (SELECT run_id FROM lock_owners) \
         OR (r.issue_id IS NULL AND r.scope_kind = 'issue') \
         ) ORDER BY r.created_at, r.id"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(json!(issue_ids).to_string())
        .bind(company_id.to_string())
        .bind(company_id.to_string())
        .fetch_all(conn)
        .await?;
    let mut runs = Vec::with_capacity(rows.len());
    for row in rows {
        let id = parse_uuid("id", &text(&row, "id")?)?;
        let canonical = opt_uuid(&row, "issue_id")?;
        let issue_id = canonical
            .or(legacy_issue_id(&row, canonical)?)
            .filter(|id| issue_ids.contains(id))
            .or(opt_uuid(&row, "locked_issue_id")?);
        if let Some(issue_id) = issue_id {
            runs.push(PreviewRun {
                id,
                issue_id,
                agent_id: parse_uuid("agent_id", &text(&row, "agent_id")?)?,
                status: run_status(&text(&row, "status")?)?,
                started_at: opt_text(&row, "started_at")?,
                created_at: text(&row, "created_at")?,
            });
        }
    }
    Ok(runs)
}

fn legacy_issue_id(row: &AnyRow, canonical: Option<Uuid>) -> StoreResult<Option<Uuid>> {
    if canonical.is_some() || text(row, "scope_kind")? != "issue" {
        return Ok(None);
    }
    Ok(opt_json(row, "context_snapshot")?
        .as_ref()
        .and_then(json_issue_id))
}

#[derive(Clone, Copy)]
struct HoldScope {
    id: Uuid,
    root_issue_id: Uuid,
}

async fn active_snapshot_holds(
    conn: &mut AnyConnection,
    company_id: Uuid,
    root_id: Uuid,
) -> StoreResult<HashMap<Uuid, Vec<HoldScope>>> {
    let query = subtree_query!(
        "SELECT m.issue_id, h.id, h.root_issue_id FROM issue_tree_hold_members m \
         JOIN subtree s ON m.issue_id = s.id \
         JOIN issue_tree_holds h ON h.company_id = m.company_id AND h.id = m.hold_id \
         WHERE m.company_id = ? AND h.status = 'active' AND h.mode <> 'pause' \
         ORDER BY h.created_at, h.id"
    );
    let rows = sqlx::query(query)
        .bind(company_id.to_string())
        .bind(root_id.to_string())
        .bind(company_id.to_string())
        .bind(company_id.to_string())
        .fetch_all(conn)
        .await?;
    let mut holds: HashMap<_, Vec<_>> = HashMap::new();
    for row in rows {
        let issue_id = parse_uuid("issue_id", &text(&row, "issue_id")?)?;
        holds.entry(issue_id).or_default().push(HoldScope {
            id: parse_uuid("id", &text(&row, "id")?)?,
            root_issue_id: parse_uuid("root_issue_id", &text(&row, "root_issue_id")?)?,
        });
    }
    Ok(holds)
}

#[derive(Default)]
struct CancelSnapshots {
    hold_ids: Vec<Uuid>,
    statuses: HashMap<Uuid, IssueStatus>,
    member_ids: BTreeSet<Uuid>,
}

async fn cancel_snapshots(
    conn: &mut AnyConnection,
    company_id: Uuid,
    root_id: Uuid,
) -> StoreResult<CancelSnapshots> {
    let holds = list_holds_on(
        conn,
        company_id,
        root_id,
        Some(HoldStatus::Active),
        Some(TreeMode::Cancel),
    )
    .await?;
    let mut snapshots = CancelSnapshots::default();
    for hold in holds {
        snapshots.hold_ids.push(hold.id);
        for member in load_members(conn, company_id, hold.id).await? {
            snapshots.member_ids.insert(member.issue_id);
            if !member.skipped {
                snapshots
                    .statuses
                    .insert(member.issue_id, member.issue_status);
            }
        }
    }
    Ok(snapshots)
}

async fn readable_tree_issues_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    actor: &TreeControlActor,
    issue_ids: &BTreeSet<Uuid>,
) -> StoreResult<BTreeSet<Uuid>> {
    let scope = if actor.instance_admin {
        ReadScope::Admin(actor.user_id.clone())
    } else {
        ReadScope::User(actor.user_id.clone())
    };
    readable_issue_ids_on(conn, company_id, &scope, issue_ids).await
}

fn require_readable_scope(
    required: &BTreeSet<Uuid>,
    readable: &BTreeSet<Uuid>,
    root_id: Uuid,
) -> StoreResult<()> {
    if !readable.contains(&root_id) {
        return Err(StoreError::NotFound("Root issue not found".into()));
    }
    if !required.is_subset(readable) {
        return Err(StoreError::TreeControlForbidden);
    }
    Ok(())
}

struct TreeOperation {
    tree: Vec<TreeIssue>,
    pause_holds: Vec<TreeHold>,
    cancel_snapshots: CancelSnapshots,
    resume_candidates: BTreeSet<Uuid>,
}

async fn load_tree_operation(
    conn: &mut AnyConnection,
    company_id: Uuid,
    root_id: Uuid,
    mode: TreeMode,
) -> StoreResult<TreeOperation> {
    let tree = tree_issues(conn, company_id, root_id).await?;
    let pause_holds = pause_holds_in_tree(conn, company_id, root_id).await?;
    let cancel_snapshots = if mode == TreeMode::Restore {
        cancel_snapshots(conn, company_id, root_id).await?
    } else {
        CancelSnapshots::default()
    };
    let mut resume_candidates = BTreeSet::new();
    if mode == TreeMode::Resume {
        for hold in &pause_holds {
            let members = load_members(conn, company_id, hold.id).await?;
            resume_candidates.extend(collect_resume_candidates(conn, hold, &members).await?);
        }
    }
    Ok(TreeOperation {
        tree,
        pause_holds,
        cancel_snapshots,
        resume_candidates,
    })
}

fn skip_reason(
    mode: TreeMode,
    status: IssueStatus,
    pause_held: bool,
    cancel_snapshot: Option<IssueStatus>,
) -> Option<&'static str> {
    if mode == TreeMode::Restore {
        return match (status, cancel_snapshot) {
            (IssueStatus::Cancelled, Some(old)) if !old.is_terminal() => None,
            (IssueStatus::Cancelled, Some(_)) => Some("terminal_status"),
            (IssueStatus::Cancelled, None) => Some("not_cancelled_by_tree_control"),
            (_, Some(_)) => Some("changed_after_cancel"),
            (_, None) => Some("not_cancelled"),
        };
    }
    match mode {
        _ if status.is_terminal() => Some("terminal_status"),
        TreeMode::Pause if pause_held => Some("already_held"),
        TreeMode::Resume if !pause_held => Some("not_held"),
        _ => None,
    }
}

fn preview_agents(
    issues: &[PreviewIssue],
    mode: TreeMode,
    still_paused: &BTreeSet<Uuid>,
) -> Vec<PreviewAgent> {
    let mut agents = BTreeMap::new();
    for issue in issues.iter().filter(|issue| !issue.skipped) {
        let run_agent = issue.active_run.as_ref().map(|run| run.agent_id);
        let mut targets = BTreeSet::new();
        if mode != TreeMode::Resume
            || (resume_executable(issue.status) && !still_paused.contains(&issue.id))
        {
            targets.extend(issue.assignee_agent_id);
        }
        if mode != TreeMode::Resume {
            targets.extend(run_agent);
        }
        for agent_id in targets {
            let agent = agents.entry(agent_id).or_insert(PreviewAgent {
                agent_id,
                issue_count: 0,
                active_run_count: 0,
            });
            agent.issue_count += 1;
            agent.active_run_count += usize::from(run_agent == Some(agent_id));
        }
    }
    agents.into_values().collect()
}

fn preview_warnings(
    issues: &[PreviewIssue],
    active_runs: &[PreviewRun],
    mode: TreeMode,
    still_paused: &BTreeSet<Uuid>,
) -> Vec<PreviewWarning> {
    let affected: HashSet<_> = issues
        .iter()
        .filter(|issue| !issue.skipped)
        .map(|issue| issue.id)
        .collect();
    let mut warnings = Vec::new();
    let mut warning = |code, message, ids: BTreeSet<_>| {
        warnings.push(PreviewWarning {
            code,
            message,
            issue_ids: ids.into_iter().collect(),
        })
    };
    if affected.is_empty() {
        warning(
            "no_affected_issues",
            "No issues in this subtree match the requested control action.",
            BTreeSet::new(),
        );
    }
    if matches!(mode, TreeMode::Pause | TreeMode::Cancel) {
        for (running, code, message) in [
            (
                true,
                "running_runs_present",
                "Some affected issues have running heartbeat runs.",
            ),
            (
                false,
                "queued_runs_present",
                "Some affected issues have queued heartbeat runs.",
            ),
        ] {
            let ids: BTreeSet<_> = active_runs
                .iter()
                .filter(|run| {
                    affected.contains(&run.issue_id)
                        && (run.status == HeartbeatRunStatus::Running) == running
                })
                .map(|run| run.issue_id)
                .collect();
            if !ids.is_empty() {
                warning(code, message, ids);
            }
        }
    }
    if mode == TreeMode::Resume {
        if affected.is_empty() {
            warning(
                "no_active_pause_holds",
                "No active pause holds were found in this subtree.",
                BTreeSet::new(),
            );
        }
        if !still_paused.is_empty() {
            warning(
                "resume_tasks_remain_paused",
                "Some tasks will remain paused by holds outside this subtree.",
                still_paused.clone(),
            );
        }
        let idle: BTreeSet<_> = issues
            .iter()
            .filter(|issue| {
                !issue.skipped
                    && !still_paused.contains(&issue.id)
                    && (!resume_executable(issue.status) || issue.assignee_agent_id.is_none())
            })
            .map(|issue| issue.id)
            .collect();
        if !idle.is_empty() {
            warning(
                "resume_tasks_remain_idle",
                "Blocked, backlog, and unassigned tasks will be unpaused but will not start.",
                idle,
            );
        }
    }
    if mode == TreeMode::Restore {
        let changed: BTreeSet<_> = issues
            .iter()
            .filter(|issue| issue.skip_reason == Some("changed_after_cancel"))
            .map(|issue| issue.id)
            .collect();
        if !changed.is_empty() {
            warning(
                "restore_conflicts_present",
                "Some issues changed after subtree cancellation and will be skipped.",
                changed,
            );
        }
    }
    warnings
}

async fn preview_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    root_id: Uuid,
    mode: TreeMode,
    policy: ReleasePolicy,
    operation: &TreeOperation,
    actor: &TreeControlActor,
) -> StoreResult<TreePreview> {
    let mut snapshot_holds = active_snapshot_holds(conn, company_id, root_id).await?;
    let ancestor_pauses: Vec<_> = pause_ancestry(company_id, root_id, false)
        .fetch_all(&mut *conn)
        .await?
        .iter()
        .map(|row| {
            Ok(HoldScope {
                id: parse_uuid("hold_id", &text(row, "hold_id")?)?,
                root_issue_id: parse_uuid("root_issue_id", &text(row, "root_issue_id")?)?,
            })
        })
        .collect::<StoreResult<_>>()?;
    let required: BTreeSet<_> = operation
        .tree
        .iter()
        .map(|issue| issue.id)
        .chain(operation.cancel_snapshots.member_ids.iter().copied())
        .chain(operation.resume_candidates.iter().copied())
        .collect();
    let mut referenced = required.clone();
    referenced.extend(
        ancestor_pauses
            .iter()
            .chain(snapshot_holds.values().flatten())
            .map(|hold| hold.root_issue_id),
    );
    referenced.extend(operation.tree.iter().filter_map(|issue| issue.parent_id));
    let readable = readable_tree_issues_on(conn, company_id, actor, &referenced).await?;
    require_readable_scope(&required, &readable, root_id)?;

    let issue_ids = operation.tree.iter().map(|issue| issue.id).collect();
    let mut active_runs = active_runs(conn, company_id, &issue_ids).await?;
    let mut first_run_by_issue = HashMap::new();
    for run in &active_runs {
        first_run_by_issue
            .entry(run.issue_id)
            .or_insert_with(|| run.clone());
    }
    active_runs.sort_by_key(|run| (run.issue_id, run.id));

    let local_pause_ids: HashSet<_> = operation.pause_holds.iter().map(|hold| hold.id).collect();
    let ancestor_pause_ids: HashSet<_> = ancestor_pauses.iter().map(|hold| hold.id).collect();
    let mut pauses_by_root: HashMap<Uuid, Vec<HoldScope>> = HashMap::new();
    for hold in operation
        .pause_holds
        .iter()
        .filter(|hold| !ancestor_pause_ids.contains(&hold.id))
    {
        pauses_by_root
            .entry(hold.root_issue_id)
            .or_default()
            .push(HoldScope {
                id: hold.id,
                root_issue_id: hold.root_issue_id,
            });
    }
    let mut coverage: HashMap<Uuid, Vec<HoldScope>> = HashMap::new();
    let mut counts_by_status = BTreeMap::new();
    let mut still_paused = BTreeSet::new();
    let mut issues = Vec::with_capacity(operation.tree.len());
    // The breadth-first walk inherits current coverage without querying the
    // ancestor chain for each member. A resume can only release roots inside
    // the requested subtree. External ancestors still determine state.
    for issue in &operation.tree {
        let mut pauses = issue
            .parent_id
            .and_then(|parent| coverage.get(&parent))
            .cloned()
            .unwrap_or_default();
        if issue.id == root_id {
            pauses.extend(ancestor_pauses.iter().copied());
        }
        pauses.extend(pauses_by_root.remove(&issue.id).unwrap_or_default());
        let pause_held = if mode == TreeMode::Resume {
            pauses.iter().any(|hold| local_pause_ids.contains(&hold.id))
        } else {
            !pauses.is_empty()
        };
        let skip_reason = skip_reason(
            mode,
            issue.status,
            pause_held,
            operation.cancel_snapshots.statuses.get(&issue.id).copied(),
        );
        if mode == TreeMode::Resume
            && skip_reason.is_none()
            && pauses
                .iter()
                .any(|hold| !local_pause_ids.contains(&hold.id))
        {
            still_paused.insert(issue.id);
        }
        let active_hold_ids = pauses
            .iter()
            .copied()
            .chain(snapshot_holds.remove(&issue.id).unwrap_or_default())
            .filter(|hold| readable.contains(&hold.root_issue_id))
            .map(|hold| hold.id)
            .collect();
        coverage.insert(issue.id, pauses);
        *counts_by_status.entry(issue.status.as_str()).or_insert(0) += 1;
        issues.push(PreviewIssue {
            id: issue.id,
            identifier: issue.identifier.clone(),
            title: issue.title.clone(),
            status: issue.status,
            parent_id: issue.parent_id.filter(|parent| readable.contains(parent)),
            depth: issue.depth,
            assignee_agent_id: issue.assignee_agent_id,
            assignee_user_id: issue.assignee_user_id.clone(),
            active_run: first_run_by_issue.remove(&issue.id),
            active_hold_ids,
            action: mode,
            skipped: skip_reason.is_some(),
            skip_reason,
        });
    }
    let skipped_issues: Vec<_> = issues
        .iter()
        .filter(|issue| issue.skipped)
        .cloned()
        .collect();
    let affected_agents = preview_agents(&issues, mode, &still_paused);
    let warnings = preview_warnings(&issues, &active_runs, mode, &still_paused);
    let running = active_runs
        .iter()
        .filter(|run| run.status == HeartbeatRunStatus::Running)
        .count();
    Ok(TreePreview {
        company_id,
        root_issue_id: root_id,
        mode,
        generated_at: fmt_time(now()),
        release_policy: policy,
        totals: PreviewTotals {
            total_issues: issues.len(),
            affected_issues: issues.len() - skipped_issues.len(),
            skipped_issues: skipped_issues.len(),
            active_runs: running,
            queued_runs: active_runs.len() - running,
            affected_agents: affected_agents.len(),
        },
        counts_by_status,
        issues,
        skipped_issues,
        active_runs,
        affected_agents,
        warnings,
    })
}

async fn insert_snapshot(
    conn: &mut AnyConnection,
    hold_id: Uuid,
    preview: &TreePreview,
    tree: &[TreeIssue],
    reason: Option<&str>,
    user_id: &str,
    stamp: &str,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO issue_tree_holds (id, company_id, root_issue_id, mode, reason, release_policy, \
         created_by_actor_type, created_by_user_id, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, 'user', ?, ?, ?)",
    )
    .bind(hold_id.to_string())
    .bind(preview.company_id.to_string())
    .bind(preview.root_issue_id.to_string())
    .bind(preview.mode.as_str())
    .bind(reason)
    .bind(policy_json(&preview.release_policy)?)
    .bind(user_id)
    .bind(stamp)
    .bind(stamp)
    .execute(&mut *conn)
    .await?;
    for (issue, current) in preview.issues.iter().zip(tree) {
        sqlx::query(
            "INSERT INTO issue_tree_hold_members (id, company_id, hold_id, issue_id, parent_issue_id, \
             depth, issue_identifier, issue_title, issue_status, assignee_agent_id, assignee_user_id, \
             active_run_id, active_run_status, skipped, skip_reason, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(new_id().to_string())
        .bind(preview.company_id.to_string())
        .bind(hold_id.to_string())
        .bind(issue.id.to_string())
        .bind(current.parent_id.map(|id| id.to_string()))
        .bind(issue.depth)
        .bind(issue.identifier.as_deref())
        .bind(&issue.title)
        .bind(issue.status.as_str())
        .bind(issue.assignee_agent_id.map(|id| id.to_string()))
        .bind(issue.assignee_user_id.as_deref())
        .bind(issue.active_run.as_ref().map(|run| run.id.to_string()))
        .bind(issue.active_run.as_ref().map(|run| run.status.as_str()))
        .bind(i32::from(issue.skipped))
        .bind(issue.skip_reason)
        .bind(stamp)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

enum WakeCancellation {
    Hold { hold_id: Uuid, root_id: Uuid },
    Decision { decision_id: Uuid, root_id: Uuid },
}

async fn cancel_unclaimed_wakes(
    conn: &mut AnyConnection,
    company_id: Uuid,
    issue_ids: &HashSet<Uuid>,
    source: WakeCancellation,
    reason: &str,
    stamp: &str,
) -> StoreResult<()> {
    let (action, audit_scope) = match source {
        WakeCancellation::Hold { hold_id, root_id } => (
            if reason == PAUSE_CANCEL_REASON {
                WAKE_DEFERRED_ACTION
            } else {
                "issue.tree_cancel_wakeup_cancelled"
            },
            json!({"holdId": hold_id, "rootIssueId": root_id}),
        ),
        WakeCancellation::Decision {
            decision_id,
            root_id,
        } => (
            "issue.decision_cancel_wakeup_cancelled",
            json!({"decisionId": decision_id, "rootIssueId": root_id}),
        ),
    };
    let unclaimed = sqlx::query(
        "SELECT w.id, w.agent_id, w.payload, w.reason FROM agent_wakeup_requests w \
         WHERE w.company_id = ? AND w.status IN ('queued', 'deferred_issue_execution') \
         AND NOT EXISTS (SELECT 1 FROM heartbeat_runs r WHERE r.company_id = w.company_id AND r.id = w.run_id)",
    )
    .bind(company_id.to_string())
    .fetch_all(&mut *conn)
    .await?;
    for row in unclaimed {
        let Some(issue_id) = opt_json(&row, "payload")?
            .as_ref()
            .and_then(json_issue_id)
            .filter(|id| issue_ids.contains(id))
        else {
            continue;
        };
        let wake_id = text(&row, "id")?;
        let updated = sqlx::query(
            "UPDATE agent_wakeup_requests SET status = 'cancelled', error = ?, finished_at = ?, updated_at = ? \
             WHERE company_id = ? AND id = ? AND status IN ('queued', 'deferred_issue_execution')",
        )
        .bind(reason)
        .bind(stamp)
        .bind(stamp)
        .bind(company_id.to_string())
        .bind(&wake_id)
        .execute(&mut *conn)
        .await?;
        if updated.rows_affected() != 0 {
            let mut details = audit_scope.clone();
            details["wakeupRequestId"] = json!(wake_id);
            details["agentId"] = json!(text(&row, "agent_id")?);
            details["previousReason"] = json!(opt_text(&row, "reason")?);
            audit(
                conn, company_id, issue_id, "system", "system", action, &details, stamp,
            )
            .await?;
        }
    }
    Ok(())
}

/// Stop work for the issues already validated against the signed decision.
/// The caller owns the tree transaction and signals executors after commit.
pub(super) async fn interrupt_decision_tree(
    conn: &mut AnyConnection,
    company_id: Uuid,
    decision_id: Uuid,
    root_id: Uuid,
    issue_ids: &[Uuid],
    stamp: &str,
) -> StoreResult<Vec<Uuid>> {
    let issue_ids = issue_ids.iter().copied().collect();
    let mut interrupted = Vec::new();
    for run in active_runs(conn, company_id, &issue_ids).await? {
        if interrupt_run(
            conn,
            company_id,
            run.id,
            None,
            DECISION_CANCEL_REASON,
            None,
            stamp,
        )
        .await?
        {
            interrupted.push(run.id);
        }
    }
    cancel_unclaimed_wakes(
        conn,
        company_id,
        &issue_ids,
        WakeCancellation::Decision {
            decision_id,
            root_id,
        },
        DECISION_CANCEL_REASON,
        stamp,
    )
    .await?;
    Ok(interrupted)
}

/// Why the run of a task is stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStop {
    Cancelled,
    /// Somebody else has the task now.
    Reassigned,
    /// A person has said something it is to hear at once.
    Interrupted,
    /// Somebody wants the messages that wait for its end heard at once.
    Waiting,
}

impl TaskStop {
    fn words(self) -> (&'static str, &'static str) {
        match self {
            Self::Cancelled => (ISSUE_CANCEL_REASON, "issue_cancelled"),
            Self::Reassigned => ("Cancelled before issue reassignment", "issue_reassigned"),
            Self::Interrupted => ("Interrupted by board comment", "operator_interrupted"),
            Self::Waiting => (
                "Interrupted to send queued messages",
                "operator_interrupted",
            ),
        }
    }
}

/// `previous_assignee` is who worked on it, and `except` a run that is to go
/// on, as it is the one that asks for this.
pub(super) async fn interrupt_running_issue(
    conn: &mut AnyConnection,
    issue: &Issue,
    (previous_assignee, except): (Option<Uuid>, Option<Uuid>),
    why: TaskStop,
    stamp: &str,
) -> StoreResult<Option<Uuid>> {
    let runs = active_runs(conn, issue.company_id, &HashSet::from([issue.id])).await?;
    let running = runs
        .iter()
        .filter(|run| run.status == HeartbeatRunStatus::Running);
    let run = running
        .clone()
        .find(|run| Some(run.id) == issue.execution_run_id)
        .or_else(|| {
            running
                .rev()
                .find(|run| Some(run.agent_id) == previous_assignee)
        });
    let (reason, code) = why.words();
    if let Some(run) = run.filter(|run| Some(run.id) != except)
        && interrupt_run(
            conn,
            issue.company_id,
            run.id,
            None,
            reason,
            Some(code),
            stamp,
        )
        .await?
    {
        return Ok(Some(run.id));
    }
    Ok(None)
}

async fn cancel_statuses(
    conn: &mut AnyConnection,
    preview: &TreePreview,
    user_id: &str,
    stamp: &str,
) -> StoreResult<Vec<Uuid>> {
    const PROPOSAL_EXPIRY_REASON: &str = "Issue closed before the secret proposal was resolved";

    let mut cancelled = Vec::new();
    let mut linked_proposals = Vec::new();
    for issue in preview.issues.iter().filter(|issue| !issue.skipped) {
        let status = sqlx::query(
            "UPDATE issues SET status = 'cancelled', cancelled_at = ?, completed_at = NULL, updated_at = ? \
             WHERE company_id = ? AND id = ? AND status NOT IN ('done', 'cancelled')",
        )
        .bind(stamp)
        .bind(stamp)
        .bind(preview.company_id.to_string())
        .bind(issue.id.to_string())
        .execute(&mut *conn)
        .await?;
        if status.rows_affected() != 0 {
            cancelled.push(issue.id);
            let interactions = sqlx::query(
                "SELECT id, payload FROM issue_thread_interactions \
                 WHERE company_id = ? AND issue_id = ? AND status = 'pending' AND kind = 'request_confirmation'",
            )
            .bind(preview.company_id.to_string())
            .bind(issue.id.to_string())
            .fetch_all(&mut *conn)
            .await?;
            for interaction in interactions {
                let Some(proposal_id) = opt_json(&interaction, "payload")?
                    .as_ref()
                    .and_then(|payload| json_id(&payload["secretProposal"], "proposalId"))
                else {
                    continue;
                };
                let interaction_id = parse_uuid("id", &text(&interaction, "id")?)?;
                let proposal = sqlx::query(
                    "SELECT status, kind, origin_issue_id FROM company_secret_proposals \
                     WHERE company_id = ? AND id = ? AND interaction_id = ?",
                )
                .bind(preview.company_id.to_string())
                .bind(proposal_id.to_string())
                .bind(interaction_id.to_string())
                .fetch_optional(&mut *conn)
                .await?
                .ok_or_else(|| {
                    StoreError::Conflict(
                        "Secret proposal is no longer linked to the confirmation".into(),
                    )
                })?;
                // The normal expiry sweep can settle the proposal before its
                // confirmation is updated. Preserve that terminal decision.
                if text(&proposal, "status")? != "pending" {
                    continue;
                }
                linked_proposals.push((
                    text(&proposal, "kind")? == "secret",
                    proposal_id,
                    interaction_id,
                    opt_uuid(&proposal, "origin_issue_id")?,
                ));
            }
        }
    }
    // Resolve linked bindings first. The ordinary secret transition rejects
    // pending dependent bindings, including any outside this cancellation.
    linked_proposals.sort_unstable();
    for (_, proposal_id, interaction_id, origin_issue_id) in linked_proposals {
        Store::transition_secret_proposal_on(
            conn,
            preview.company_id,
            proposal_id,
            Some(interaction_id),
            "expired",
            Some(user_id),
            Some(PROPOSAL_EXPIRY_REASON),
            stamp,
        )
        .await?;
        sqlx::query(
            "INSERT INTO activity_log (id, company_id, actor_type, actor_id, action, entity_type, \
             entity_id, agent_id, run_id, details, created_at) \
             SELECT ?, company_id, 'user', ?, 'secret.proposal.expired', 'company_secret_proposal', \
                    id, proposed_by_agent_id, origin_run_id, ?, ? \
             FROM company_secret_proposals WHERE company_id = ? AND id = ?",
        )
        .bind(new_id().to_string())
        .bind(user_id)
        .bind(json!({
            "ciphertextScrubbed": true,
            "issueId": origin_issue_id,
            "interactionId": interaction_id,
            "reason": PROPOSAL_EXPIRY_REASON,
        }).to_string())
        .bind(stamp)
        .bind(preview.company_id.to_string())
        .bind(proposal_id.to_string())
        .execute(&mut *conn)
        .await?;
    }
    for issue_id in &cancelled {
        sqlx::query(
            "UPDATE issue_thread_interactions SET status = 'expired', resolved_at = ?, \
             resolved_by_user_id = ?, updated_at = ? \
             WHERE company_id = ? AND issue_id = ? AND status = 'pending'",
        )
        .bind(stamp)
        .bind(user_id)
        .bind(stamp)
        .bind(preview.company_id.to_string())
        .bind(issue_id.to_string())
        .execute(&mut *conn)
        .await?;
    }
    Ok(cancelled)
}

async fn restore_statuses(
    conn: &mut AnyConnection,
    preview: &TreePreview,
    snapshots: &HashMap<Uuid, IssueStatus>,
    stamp: &str,
) -> StoreResult<Vec<Uuid>> {
    let mut restored = Vec::new();
    for issue in preview.issues.iter().filter(|issue| !issue.skipped) {
        // The run behind an `in_progress` issue was cancelled
        // with the tree, so it goes back to the queue; finished
        // work stays as it is (upstream
        // `restoreStatusFromCancelSnapshot`).
        let status = match snapshots.get(&issue.id) {
            Some(IssueStatus::InProgress) => IssueStatus::Todo,
            Some(IssueStatus::Done | IssueStatus::Cancelled) | None => continue,
            Some(status) => *status,
        };
        let result = sqlx::query(
            "UPDATE issues SET status = ?, cancelled_at = NULL, completed_at = NULL, \
             updated_at = ? \
             WHERE company_id = ? AND id = ? AND status = 'cancelled'",
        )
        .bind(status.as_str())
        .bind(stamp)
        .bind(preview.company_id.to_string())
        .bind(issue.id.to_string())
        .execute(&mut *conn)
        .await?;
        if result.rows_affected() != 0 {
            restored.push(issue.id);
            sqlx::query(
                "UPDATE issues SET checkout_run_id = NULL, execution_run_id = NULL, execution_locked_at = NULL \
                 WHERE company_id = ? AND id = ? AND NOT EXISTS (SELECT 1 FROM heartbeat_runs r \
                   WHERE r.company_id = issues.company_id AND (r.id = issues.checkout_run_id OR r.id = issues.execution_run_id) \
                     AND r.tree_executor_boot_id IS NOT NULL)",
            )
            .bind(preview.company_id.to_string())
            .bind(issue.id.to_string())
            .execute(&mut *conn)
            .await?;
        }
    }
    Ok(restored)
}

async fn mark_released(
    conn: &mut AnyConnection,
    company_id: Uuid,
    hold_id: Uuid,
    user_id: &str,
    reason: Option<&str>,
    policy: Option<&ReleasePolicy>,
    metadata: Option<&Value>,
    stamp: &str,
) -> StoreResult<()> {
    let released = sqlx::query(
        "UPDATE issue_tree_holds SET status = 'released', released_at = ?, released_by_actor_type = 'user', \
         released_by_user_id = ?, release_reason = ?, release_policy = COALESCE(?, release_policy), \
         release_metadata = ?, updated_at = ? WHERE company_id = ? AND id = ? AND status = 'active'",
    )
    .bind(stamp)
    .bind(user_id)
    .bind(reason)
    .bind(policy.map(policy_json).transpose()?)
    .bind(metadata.map(Value::to_string))
    .bind(stamp)
    .bind(company_id.to_string())
    .bind(hold_id.to_string())
    .execute(conn)
    .await?;
    if released.rows_affected() == 0 {
        return Err(StoreError::Conflict(
            "Issue tree hold is already released".into(),
        ));
    }
    Ok(())
}

async fn pause_holds_in_tree(
    conn: &mut AnyConnection,
    company_id: Uuid,
    root_id: Uuid,
) -> StoreResult<Vec<TreeHold>> {
    let query = subtree_query!(
        "SELECT h.* FROM issue_tree_holds h JOIN subtree s ON h.root_issue_id = s.id \
         WHERE h.company_id = ? AND h.mode = 'pause' AND h.status = 'active' ORDER BY h.created_at, h.id"
    );
    let rows = sqlx::query(query)
        .bind(company_id.to_string())
        .bind(root_id.to_string())
        .bind(company_id.to_string())
        .bind(company_id.to_string())
        .fetch_all(conn)
        .await?;
    rows.iter().map(hold_from).collect()
}

async fn collect_resume_candidates(
    conn: &mut AnyConnection,
    hold: &TreeHold,
    members: &[HoldMember],
) -> StoreResult<BTreeSet<Uuid>> {
    let mut issues: BTreeSet<Uuid> = members.iter().map(|member| member.issue_id).collect();
    issues.extend(
        tree_issues(conn, hold.company_id, hold.root_issue_id)
            .await?
            .into_iter()
            .map(|issue| issue.id),
    );
    let rows = sqlx::query(
        "SELECT issue_id, context_snapshot, scope_kind FROM heartbeat_runs \
         WHERE company_id = ? AND tree_pause_hold_id = ? AND tree_pause_resumed_at IS NULL",
    )
    .bind(hold.company_id.to_string())
    .bind(hold.id.to_string())
    .fetch_all(&mut *conn)
    .await?;
    let mut legacy = BTreeSet::new();
    for row in rows {
        let canonical = opt_uuid(&row, "issue_id")?;
        issues.extend(canonical);
        legacy.extend(legacy_issue_id(&row, canonical)?);
    }
    if !legacy.is_empty() {
        issues.extend(
            readable_issue_ids_on(conn, hold.company_id, &ReadScope::System, &legacy).await?,
        );
    }
    Ok(issues)
}

struct ResumeRun {
    id: Uuid,
    hold_id: Uuid,
    agent_id: Uuid,
}

/// The run a pause interrupted, if it is still the task's latest. Replies
/// and runs stopped for lack of access did none of the task's work, so
/// they do not count.
async fn owed_resume(
    conn: &mut AnyConnection,
    company_id: Uuid,
    issue_id: Uuid,
) -> StoreResult<Option<ResumeRun>> {
    // Canonical Rust runs carry issue_id. Keep the fallback for migrated or
    // older issue-scoped runs which carry the issue only in their snapshot.
    let canonical = sqlx::query(
        "SELECT id, agent_id, status, tree_pause_hold_id, tree_pause_resumed_at, created_at \
         FROM heartbeat_runs WHERE company_id = ? AND issue_id = ? AND tree_reply_only = 0 \
           AND COALESCE(error_code, '') <> ? \
         ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(company_id.to_string())
    .bind(issue_id.to_string())
    .bind(ISSUE_ACCESS_LOST)
    .fetch_optional(&mut *conn)
    .await?;
    let cutoff = canonical
        .as_ref()
        .map(|row| text(row, "created_at"))
        .transpose()?;
    let legacy = sqlx::query(
        "SELECT id, agent_id, status, context_snapshot, scope_kind, tree_pause_hold_id, tree_pause_resumed_at, created_at \
         FROM heartbeat_runs WHERE company_id = ? AND issue_id IS NULL AND scope_kind = 'issue' \
           AND tree_reply_only = 0 AND created_at >= ? AND COALESCE(error_code, '') <> ? \
         ORDER BY created_at DESC, id DESC",
    )
    .bind(company_id.to_string())
    .bind(cutoff.as_deref().unwrap_or(""))
    .bind(ISSUE_ACCESS_LOST)
    .fetch_all(conn)
    .await?;
    let mut latest = canonical;
    for row in legacy {
        if legacy_issue_id(&row, None)? == Some(issue_id) {
            let legacy_key = (text(&row, "created_at")?, text(&row, "id")?);
            let canonical_key = latest
                .as_ref()
                .map(|row| Ok::<_, StoreError>((text(row, "created_at")?, text(row, "id")?)))
                .transpose()?;
            if canonical_key.is_none_or(|key| legacy_key > key) {
                latest = Some(row);
            }
            break;
        }
    }
    if let Some(row) = latest
        && text(&row, "status")? == "cancelled"
        && opt_text(&row, "tree_pause_resumed_at")?.is_none()
        && let Some(hold_id) = opt_uuid(&row, "tree_pause_hold_id")?
    {
        return Ok(Some(ResumeRun {
            id: parse_uuid("id", &text(&row, "id")?)?,
            hold_id,
            agent_id: parse_uuid("agent_id", &text(&row, "agent_id")?)?,
        }));
    }
    Ok(None)
}

async fn resume_target(
    conn: &mut AnyConnection,
    company_id: Uuid,
    issue_id: Uuid,
    restoring: bool,
) -> StoreResult<Option<Uuid>> {
    let row = sqlx::query(
        "SELECT i.status, i.assignee_agent_id FROM issues i \
         JOIN agents a ON a.company_id = i.company_id AND a.id = i.assignee_agent_id \
         WHERE i.company_id = ? AND i.id = ? AND i.assignee_user_id IS NULL \
         AND a.status NOT IN ('paused', 'terminated', 'pending_approval') \
         AND NOT EXISTS (SELECT 1 FROM issue_relations rel \
         JOIN issues blocker ON blocker.id = rel.issue_id AND blocker.company_id = rel.company_id \
         WHERE rel.company_id = i.company_id AND rel.related_issue_id = i.id AND rel.type = 'blocks' \
         AND blocker.status <> 'done') \
         AND NOT EXISTS (SELECT 1 FROM heartbeat_runs r WHERE r.company_id = i.company_id \
         AND r.issue_id = i.id AND r.status IN ('queued', 'running', 'scheduled_retry') \
         AND NOT (r.status = 'running' AND r.tree_reply_only = 1))",
    )
    .bind(company_id.to_string())
    .bind(issue_id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let status = issue_status(&text(&row, "status")?)?;
    if (!restoring && !resume_executable(status)) || status.is_terminal() {
        return Ok(None);
    }
    opt_uuid(&row, "assignee_agent_id")
}

struct ResumeWork<'a> {
    company_id: Uuid,
    root_id: Uuid,
    hold_id: Uuid,
    user_id: &'a str,
    reason: &'static str,
    candidates: BTreeSet<Uuid>,
    explicit: BTreeSet<Uuid>,
}

impl Store {
    /// All hold and dispatch mutations acquire the same database lock before
    /// reading. SQLite serializes writers; Postgres serializes these changes
    /// per tenant, and the subsequent reads see the winning committed state.
    pub async fn begin_tree_write(&self, company_id: Uuid) -> StoreResult<Transaction<'_, Any>> {
        if self.sqlite {
            return self.begin_write().await;
        }
        let mut tx = self
            .pool
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext(?)::bigint)")
            .bind(format!("issue_tree_control:{company_id}"))
            .execute(&mut *tx)
            .await?;
        Ok(tx)
    }

    pub async fn verify_human_comment_wake(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        payload: &Value,
        user_id: &str,
    ) -> StoreResult<bool> {
        let mut conn = self.pool.acquire().await?;
        verified_interaction(
            &mut conn,
            company_id,
            issue_id,
            payload,
            Some("user"),
            Some(user_id),
        )
        .await
    }

    pub async fn active_issue_tree_pause(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
    ) -> StoreResult<Option<TreePauseGate>> {
        let mut conn = self.pool.acquire().await?;
        active_pause(&mut conn, company_id, issue_id).await
    }

    pub async fn tree_hold_roots(
        &self,
        company_id: Uuid,
        hold_ids: &BTreeSet<Uuid>,
    ) -> StoreResult<BTreeMap<Uuid, Uuid>> {
        let mut roots = BTreeMap::new();
        let ids: Vec<_> = hold_ids.iter().map(Uuid::to_string).collect();
        for chunk in ids.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT id, root_issue_id FROM issue_tree_holds WHERE company_id = ? \
                 AND id IN ({placeholders})"
            );
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(company_id.to_string());
            for id in chunk {
                query = query.bind(id);
            }
            for row in query.fetch_all(&self.pool).await? {
                roots.insert(
                    parse_uuid("id", &text(&row, "id")?)?,
                    parse_uuid("root_issue_id", &text(&row, "root_issue_id")?)?,
                );
            }
        }
        Ok(roots)
    }

    pub async fn readable_tree_issues(
        &self,
        company_id: Uuid,
        actor: &TreeControlActor,
        issue_ids: &BTreeSet<Uuid>,
    ) -> StoreResult<BTreeSet<Uuid>> {
        let mut conn = self.pool.acquire().await?;
        readable_tree_issues_on(&mut conn, company_id, actor, issue_ids).await
    }

    pub async fn preview_issue_tree_control(
        &self,
        company_id: Uuid,
        root_id: Uuid,
        mode: TreeMode,
        policy: Option<ReleasePolicy>,
        actor: &TreeControlActor,
    ) -> StoreResult<TreePreview> {
        let mut tx = self.begin_tree_write(company_id).await?;
        let operation = load_tree_operation(&mut tx, company_id, root_id, mode).await?;
        let preview = preview_on(
            &mut tx,
            company_id,
            root_id,
            mode,
            policy.unwrap_or_default(),
            &operation,
            actor,
        )
        .await?;
        let user_id = &actor.user_id;
        audit(&mut tx, company_id, root_id, "user", user_id, "issue.tree_control_previewed", &json!({
            "mode": mode, "totals": preview.totals,
            "warningCodes": preview.warnings.iter().map(|warning| warning.code).collect::<Vec<_>>(),
        }), &preview.generated_at).await?;
        tx.commit().await?;
        Ok(preview)
    }

    pub async fn get_issue_tree_hold(
        &self,
        company_id: Uuid,
        root_id: Uuid,
        hold_id: Uuid,
    ) -> StoreResult<TreeHold> {
        let mut conn = self.pool.acquire().await?;
        let mut hold = load_hold(&mut conn, company_id, hold_id).await?;
        if hold.root_issue_id != root_id {
            return Err(StoreError::NotFound("Issue tree hold not found".into()));
        }
        hold.members = Some(load_members(&mut conn, company_id, hold_id).await?);
        Ok(hold)
    }

    pub async fn list_issue_tree_holds(
        &self,
        company_id: Uuid,
        root_id: Uuid,
        status: Option<HoldStatus>,
        mode: Option<TreeMode>,
        include_members: bool,
    ) -> StoreResult<Vec<TreeHold>> {
        let mut conn = self.pool.acquire().await?;
        let mut holds = list_holds_on(&mut conn, company_id, root_id, status, mode).await?;
        if include_members {
            for hold in &mut holds {
                hold.members = Some(load_members(&mut conn, company_id, hold.id).await?);
            }
        }
        Ok(holds)
    }

    pub async fn create_issue_tree_hold(
        &self,
        company_id: Uuid,
        root_id: Uuid,
        mode: TreeMode,
        options: HoldOptions,
        actor: &TreeControlActor,
    ) -> StoreResult<TreeHoldCreated> {
        options.require_supported_policy()?;
        let mut tx = self.begin_tree_write(company_id).await?;
        let operation = load_tree_operation(&mut tx, company_id, root_id, mode).await?;
        let preview = preview_on(
            &mut tx,
            company_id,
            root_id,
            mode,
            options.release_policy.clone().unwrap_or_default(),
            &operation,
            actor,
        )
        .await?;
        let user_id = actor.user_id.as_str();
        if mode == TreeMode::Cancel && operation.tree[0].conversation_agent_id.is_some() {
            return Err(StoreError::TreeControlInvalid(
                "Stop the active reply instead of cancelling the persistent conversation".into(),
            ));
        }
        let hold_id = new_id();
        let stamp = fmt_time(now());
        insert_snapshot(
            &mut tx,
            hold_id,
            &preview,
            &operation.tree,
            options.reason.as_deref(),
            user_id,
            &stamp,
        )
        .await?;
        audit(&mut tx, company_id, root_id, "user", user_id, "issue.tree_hold_created", &json!({
            "holdId": hold_id, "mode": mode, "reason": options.reason, "totals": preview.totals,
            "warningCodes": preview.warnings.iter().map(|warning| warning.code).collect::<Vec<_>>(),
        }), &stamp).await?;

        let mut interrupted_run_ids = Vec::new();
        let mut resumed_pause_hold_ids = None;
        match mode {
            TreeMode::Pause | TreeMode::Cancel => {
                let pause_id = (mode == TreeMode::Pause).then_some(hold_id);
                let reason = if pause_id.is_some() {
                    PAUSE_CANCEL_REASON
                } else {
                    TREE_CANCEL_REASON
                };
                for run in &preview.active_runs {
                    if interrupt_run(
                        &mut tx,
                        company_id,
                        run.id,
                        pause_id,
                        reason,
                        pause_id.map(|_| ISSUE_PAUSED),
                        &stamp,
                    )
                    .await?
                    {
                        interrupted_run_ids.push(run.id);
                        audit(&mut tx, company_id, run.issue_id, "user", user_id, "issue.tree_hold_run_interrupted", &json!({
                            "holdId": hold_id, "rootIssueId": root_id, "runId": run.id, "mode": mode,
                        }), &stamp).await?;
                    }
                }
                let issue_ids = operation.tree.iter().map(|issue| issue.id).collect();
                cancel_unclaimed_wakes(
                    &mut tx,
                    company_id,
                    &issue_ids,
                    WakeCancellation::Hold { hold_id, root_id },
                    reason,
                    &stamp,
                )
                .await?;
                if mode == TreeMode::Cancel {
                    let ids = cancel_statuses(&mut tx, &preview, user_id, &stamp).await?;
                    audit(&mut tx, company_id, root_id, "user", user_id, "issue.tree_cancel_status_updated", &json!({
                        "holdId": hold_id, "cancelledIssueIds": ids, "cancelledIssueCount": ids.len(),
                    }), &stamp).await?;
                }
            }
            TreeMode::Resume => {
                let ids: Vec<_> = operation.pause_holds.iter().map(|hold| hold.id).collect();
                let release_reason = options
                    .reason
                    .as_deref()
                    .unwrap_or("Subtree resume applied.");
                for pause in operation.pause_holds {
                    mark_released(&mut tx, company_id, pause.id, user_id, Some(release_reason), None, Some(&json!({
                        "resumedByResumeHoldId": hold_id, "resumeHoldMode": "tree_resume", "resumedPauseHoldId": pause.id,
                    })), &stamp).await?;
                }
                mark_released(
                    &mut tx,
                    company_id,
                    hold_id,
                    user_id,
                    Some(release_reason),
                    None,
                    Some(&json!({
                        "resumedPauseHoldIds": ids, "resumeMode": "subtree",
                    })),
                    &stamp,
                )
                .await?;
                self.dispatch_tree_work(
                    &mut tx,
                    ResumeWork {
                        company_id,
                        root_id,
                        hold_id,
                        user_id,
                        reason: RESUME_REASON,
                        candidates: operation.resume_candidates,
                        explicit: BTreeSet::new(),
                    },
                )
                .await?;
                resumed_pause_hold_ids = Some(ids);
            }
            TreeMode::Restore => {
                let snapshots = operation.cancel_snapshots;
                let restored =
                    restore_statuses(&mut tx, &preview, &snapshots.statuses, &stamp).await?;
                let cancel_hold_ids = snapshots.hold_ids;
                for cancel_id in &cancel_hold_ids {
                    mark_released(
                        &mut tx,
                        company_id,
                        *cancel_id,
                        user_id,
                        Some(
                            options
                                .reason
                                .as_deref()
                                .unwrap_or("Restored by subtree restore operation"),
                        ),
                        None,
                        Some(&json!({"restoreHoldId": hold_id, "restoredIssueIds": restored})),
                        &stamp,
                    )
                    .await?;
                }
                let details =
                    json!({"restoredIssueIds": restored, "releasedCancelHoldIds": cancel_hold_ids});
                mark_released(
                    &mut tx,
                    company_id,
                    hold_id,
                    user_id,
                    Some(
                        options
                            .reason
                            .as_deref()
                            .unwrap_or("Restore operation applied"),
                    ),
                    None,
                    Some(&details),
                    &stamp,
                )
                .await?;
                audit(&mut tx, company_id, root_id, "user", user_id, "issue.tree_restore_status_updated", &json!({
                    "holdId": hold_id, "restoredIssueIds": restored,
                    "restoredIssueCount": restored.len(), "releasedCancelHoldIds": cancel_hold_ids,
                }), &stamp).await?;
                if options.wake_agents() {
                    let explicit: BTreeSet<_> = restored.into_iter().collect();
                    self.dispatch_tree_work(
                        &mut tx,
                        ResumeWork {
                            company_id,
                            root_id,
                            hold_id,
                            user_id,
                            reason: RESTORE_REASON,
                            candidates: explicit.clone(),
                            explicit,
                        },
                    )
                    .await?;
                }
            }
        }
        let mut hold = load_hold(&mut tx, company_id, hold_id).await?;
        let mut members = load_members(&mut tx, company_id, hold_id).await?;
        if let Some(root_member) = members.iter_mut().find(|member| member.issue_id == root_id) {
            root_member.parent_issue_id = preview.issues[0].parent_id;
        }
        hold.members = Some(members);
        tx.commit().await?;
        Ok(TreeHoldCreated {
            hold,
            preview,
            resumed_pause_hold_ids,
            interrupted_run_ids,
        })
    }

    pub async fn release_issue_tree_hold(
        &self,
        company_id: Uuid,
        root_id: Uuid,
        hold_id: Uuid,
        options: HoldOptions,
        actor: &TreeControlActor,
    ) -> StoreResult<TreeHold> {
        let mut tx = self.begin_tree_write(company_id).await?;
        let hold = load_hold(&mut tx, company_id, hold_id).await?;
        if hold.root_issue_id != root_id {
            return Err(StoreError::NotFound("Issue tree hold not found".into()));
        }
        let mut members = load_members(&mut tx, company_id, hold_id).await?;
        let candidates = if hold.mode == TreeMode::Pause {
            collect_resume_candidates(&mut tx, &hold, &members).await?
        } else {
            tree_issues(&mut tx, company_id, root_id)
                .await?
                .into_iter()
                .map(|issue| issue.id)
                .collect()
        };
        // Lifting a hold changes no task, so reading the root is enough,
        // as in TS. What else it held stays unnamed (D76).
        let mut referenced = BTreeSet::from([root_id]);
        referenced.extend(members.iter().map(|member| member.issue_id));
        referenced.extend(members.iter().filter_map(|member| member.parent_issue_id));
        let readable = readable_tree_issues_on(&mut tx, company_id, actor, &referenced).await?;
        require_readable_scope(&BTreeSet::new(), &readable, root_id)?;
        let member_count = members.len();
        members.retain(|member| readable.contains(&member.issue_id));
        for member in &mut members {
            member.parent_issue_id = member.parent_issue_id.filter(|id| readable.contains(id));
        }
        options.require_supported_policy()?;
        let user_id = actor.user_id.as_str();
        let stamp = fmt_time(now());
        mark_released(
            &mut tx,
            company_id,
            hold_id,
            user_id,
            options.reason.as_deref(),
            options.release_policy.as_ref(),
            options.metadata.clone().map(Value::Object).as_ref(),
            &stamp,
        )
        .await?;
        audit(&mut tx, company_id, root_id, "user", user_id, "issue.tree_hold_released", &json!({
            "holdId": hold_id, "mode": hold.mode, "reason": options.reason, "memberCount": member_count,
        }), &stamp).await?;
        if hold.mode == TreeMode::Pause {
            // Work owed is resumed for every task; waking an agent anew
            // takes a reader of its task.
            let explicit = if options.wake_agents() {
                members.iter().map(|member| member.issue_id).collect()
            } else {
                BTreeSet::new()
            };
            self.dispatch_tree_work(
                &mut tx,
                ResumeWork {
                    company_id,
                    root_id,
                    hold_id,
                    user_id,
                    reason: RESUME_REASON,
                    candidates,
                    explicit,
                },
            )
            .await?;
        }
        let mut released = load_hold(&mut tx, company_id, hold_id).await?;
        released.members = Some(members);
        tx.commit().await?;
        Ok(released)
    }

    async fn dispatch_tree_work(
        &self,
        conn: &mut AnyConnection,
        work: ResumeWork<'_>,
    ) -> StoreResult<()> {
        let restoring = work.reason == RESTORE_REASON;
        for issue_id in work.candidates {
            let owed = if restoring {
                None
            } else {
                owed_resume(conn, work.company_id, issue_id).await?
            };
            let explicit = work.explicit.contains(&issue_id);
            if owed.is_none() && !explicit {
                continue;
            }
            if let Some(gate) = active_pause(conn, work.company_id, issue_id).await? {
                if let Some(owed) = owed
                    && owed.hold_id != gate.hold_id
                {
                    // Remember which remaining release must revisit this issue,
                    // including if it moves away before that hold is released.
                    sqlx::query(
                        "UPDATE heartbeat_runs SET tree_pause_hold_id = ? WHERE company_id = ? AND id = ? \
                         AND tree_pause_resumed_at IS NULL",
                    )
                    .bind(gate.hold_id.to_string())
                    .bind(work.company_id.to_string())
                    .bind(owed.id.to_string())
                    .execute(&mut *conn)
                    .await?;
                }
                continue;
            }
            let Some(agent_id) = resume_target(conn, work.company_id, issue_id, restoring).await?
            else {
                continue;
            };
            let owed = owed.filter(|run| run.agent_id == agent_id);
            if owed.is_none() && !explicit {
                continue;
            }
            let hold_id = owed.as_ref().map_or(work.hold_id, |run| run.hold_id);
            let mut payload = json!({
                "issueId": issue_id, "taskId": issue_id, "rootIssueId": work.root_id,
                "wakeReason": work.reason, "source": if restoring { "issue.tree_restore" } else { "issue.tree_resume" },
            });
            payload[if restoring { "restoreHoldId" } else { "holdId" }] = json!(hold_id);
            if let Some(owed) = &owed {
                payload["interruptedRunId"] = json!(owed.id);
                // A routine's work goes on for the routine.
                let origin: Option<(Option<String>, Option<String>)> = sqlx::query_as(
                    "SELECT origin_id, origin_run_id FROM issues WHERE id = ? AND company_id = ? \
                     AND origin_kind = 'routine_execution'",
                )
                .bind(issue_id.to_string())
                .bind(work.company_id.to_string())
                .fetch_optional(&mut *conn)
                .await?;
                if let Some((Some(routine), Some(run))) = origin {
                    payload["routineId"] = json!(routine);
                    payload["routineRunId"] = json!(run);
                }
            }
            let run = self
                .enqueue_wakeup_inner(
                    conn,
                    &WakeupInput {
                        company_id: work.company_id,
                        agent_id,
                        issue_id: Some(issue_id),
                        source: "assignment",
                        trigger_detail: Some("system"),
                        payload: &payload,
                        idempotency_key: None,
                        actor_type: Some("user"),
                        actor_id: Some(work.user_id),
                    },
                    super::WakeAdmission::TreeControl,
                )
                .await;
            let run = match run {
                Err(StoreError::NotStartedByOthers) => continue,
                run => run?,
            };
            let stamp = fmt_time(now());
            if let Some(owed) = owed {
                sqlx::query("UPDATE heartbeat_runs SET tree_pause_resumed_at = ? WHERE company_id = ? AND id = ?")
                    .bind(&stamp)
                    .bind(work.company_id.to_string())
                    .bind(owed.id.to_string())
                    .execute(&mut *conn)
                    .await?;
            }
            let action = if restoring {
                "issue.tree_restore_wakeup_requested"
            } else {
                "issue.tree_resume_wakeup_requested"
            };
            audit(conn, work.company_id, issue_id, "user", work.user_id, action, &json!({
                "holdId": hold_id, "rootIssueId": work.root_id, "agentId": agent_id, "runId": run.id,
            }), &stamp).await?;
        }
        Ok(())
    }

    /// Recheck after the executor installs its cancellation token. A hold
    /// committed before registration is visible through the same lock used
    /// at claim. A later commit signals the registered token.
    pub async fn admit_heartbeat_execution(
        &self,
        run: &HeartbeatRun,
    ) -> StoreResult<(HeartbeatRun, Option<VerifiedComment>)> {
        let mut tx = self.begin_tree_write(run.company_id).await?;
        let mut current = Self::get_run_on(&mut *tx, run.id).await?;
        let mut interaction_comment = None;
        let issue_id = run_issue_id(&mut tx, &current).await?;
        if current.status == HeartbeatRunStatus::Running
            && let Some(issue_id) = issue_id
            && let Some(gate) = active_pause(&mut tx, current.company_id, issue_id).await?
        {
            interaction_comment = verified_run_interaction(&mut tx, &current, issue_id).await?;
            if interaction_comment.is_none() {
                suppress_run(&mut tx, &current, &gate).await?;
                current = Self::get_run_on(&mut *tx, run.id).await?;
            }
        }
        // The last look before the prompt is built.
        if current.status == HeartbeatRunStatus::Running
            && let Some(issue_id) = issue_id
            && !Self::run_may_read_on(&mut tx, &current, issue_id).await?
        {
            stop_run_without_access(&mut tx, &current, issue_id).await?;
            current = Self::get_run_on(&mut *tx, run.id).await?;
        }
        if current.status == HeartbeatRunStatus::Running {
            let issue_key = issue_id.map(|id| id.to_string());
            let clock = self.lease_clock();
            let marked = sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE heartbeat_runs SET tree_executor_boot_id = ?, \
                    tree_executor_lease_until = {clock} + ?, tree_reply_only = ? \
                 WHERE id = ? AND company_id = ? AND status = 'running' AND tree_executor_boot_id IS NULL \
                 AND (CAST(? AS TEXT) IS NULL OR EXISTS ( \
                    SELECT 1 FROM issues i WHERE i.company_id = heartbeat_runs.company_id AND i.id = ? \
                    AND i.checkout_run_id = heartbeat_runs.id AND i.execution_run_id = heartbeat_runs.id))",
            )))
            .bind(execution_boot_id())
            .bind(EXECUTION_LEASE_DURATION.as_millis() as i64)
            .bind(i32::from(interaction_comment.is_some()))
            .bind(run.id.to_string())
            .bind(run.company_id.to_string())
            .bind(&issue_key)
            .bind(&issue_key)
            .execute(&mut *tx)
            .await?;
            if marked.rows_affected() == 0 {
                current = Self::get_run_on(&mut *tx, run.id).await?;
                if current.status == HeartbeatRunStatus::Running {
                    return Err(StoreError::Conflict(format!(
                        "run {} cannot acquire executor ownership",
                        run.id
                    )));
                }
            }
        }
        tx.commit().await?;
        current.issue_id = issue_id;
        Ok((current, interaction_comment))
    }

    /// Settle a failed preparation or admission while the claim remains unleased.
    /// A commit can have succeeded even when the caller received an error.
    pub async fn fail_unadmitted_heartbeat_execution(
        &self,
        run: &HeartbeatRun,
        message: &str,
    ) -> StoreResult<()> {
        let mut tx = self.begin_tree_write(run.company_id).await?;
        let unadmitted = sqlx::query(
            "SELECT 1 FROM heartbeat_runs WHERE company_id = ? AND id = ? \
             AND status = 'running' AND tree_executor_boot_id IS NULL",
        )
        .bind(run.company_id.to_string())
        .bind(run.id.to_string())
        .fetch_optional(&mut *tx)
        .await?
        .is_some();
        if unadmitted {
            Self::settle_run_on(
                &mut tx,
                run.id,
                run.company_id,
                HeartbeatRunStatus::Failed,
                &RunSettlement {
                    error: Some(message),
                    ..Default::default()
                },
                false,
            )
            .await?;
            tx.commit().await?;
        }
        Ok(())
    }

    /// Authorize a local launch against a single snapshot under the tree lock.
    /// The transaction ends before the adapter calls the operating system.
    pub async fn check_heartbeat_spawn(
        &self,
        run: &HeartbeatRun,
        prepared_comment: Option<&VerifiedComment>,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_tree_write(run.company_id).await?;
        let issue_key = run.issue_id.map(|id| id.to_string());
        let clock = self.lease_clock();
        let mut allowed = sqlx::query_scalar::<_, i32>(sqlx::AssertSqlSafe(format!(
            "SELECT 1 FROM heartbeat_runs r WHERE r.company_id = ? AND r.id = ? \
             AND r.status = 'running' AND r.tree_executor_boot_id = ? \
             AND r.tree_executor_lease_until > {clock} \
             AND (CAST(? AS TEXT) IS NULL OR EXISTS ( \
                 SELECT 1 FROM issues i WHERE i.company_id = r.company_id AND i.id = ? \
                   AND i.checkout_run_id = r.id AND i.execution_run_id = r.id))",
        )))
        .bind(run.company_id.to_string())
        .bind(run.id.to_string())
        .bind(execution_boot_id())
        .bind(&issue_key)
        .bind(&issue_key)
        .fetch_optional(&mut *tx)
        .await?
        .is_some();
        if allowed && let Some(issue_id) = run.issue_id {
            let pause = active_pause(&mut tx, run.company_id, issue_id).await?;
            allowed = if prepared_comment.is_some() {
                verified_run_interaction(&mut tx, run, issue_id)
                    .await?
                    .as_ref()
                    == prepared_comment
            } else {
                pause.is_none()
            };
            if !allowed && let Some(pause) = pause {
                suppress_run(&mut tx, run, &pause).await?;
            }
        }
        tx.commit().await?;
        Ok(allowed)
    }

    /// A durable stop can win during launch. Still record the group while
    /// this lease is held so the adapter can finish stopping its child.
    pub async fn record_heartbeat_process(
        &self,
        run: &HeartbeatRun,
        pid: u32,
    ) -> StoreResult<bool> {
        let clock = self.lease_clock();
        let scope = process_scope();
        let start_time = scope
            .as_ref()
            .and_then(|_| process_group_leader(i64::from(pid)).map(|(_, start_time)| start_time));
        Ok(sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE heartbeat_runs SET tree_executor_scope = ?, tree_executor_group = ?, \
                 tree_executor_group_start_time = ? \
             WHERE company_id = ? AND id = ? AND tree_executor_boot_id = ? \
             AND tree_executor_lease_until > {clock}",
        )))
        .bind(scope)
        .bind(i32::try_from(pid).ok())
        .bind(start_time)
        .bind(run.company_id.to_string())
        .bind(run.id.to_string())
        .bind(execution_boot_id())
        .execute(&self.pool)
        .await?
        .rows_affected()
            == 1)
    }

    pub async fn forget_heartbeat_process(&self, run: &HeartbeatRun, pid: u32) -> StoreResult<()> {
        sqlx::query(
            "UPDATE heartbeat_runs SET tree_executor_scope = NULL, tree_executor_group = NULL, \
                 tree_executor_group_start_time = NULL \
             WHERE company_id = ? AND id = ? AND tree_executor_boot_id = ? AND tree_executor_group = ?",
        )
        .bind(run.company_id.to_string())
        .bind(run.id.to_string())
        .bind(execution_boot_id())
        .bind(i32::try_from(pid).ok())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn renew_heartbeat_execution(&self, run: &HeartbeatRun) -> StoreResult<bool> {
        let clock = self.lease_clock();
        Ok(sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE heartbeat_runs SET tree_executor_lease_until = {clock} + ? \
             WHERE company_id = ? AND id = ? AND tree_executor_boot_id = ? \
             AND tree_executor_lease_until > {clock}",
        )))
        .bind(EXECUTION_LEASE_DURATION.as_millis() as i64)
        .bind(run.company_id.to_string())
        .bind(run.id.to_string())
        .bind(execution_boot_id())
        .execute(&self.pool)
        .await?
        .rows_affected()
            == 1)
    }

    /// The only SQL interpolations in these statements are fixed SQL
    /// fragments. Bind every run value and use the database's clock.
    pub(super) fn lease_clock(&self) -> &'static str {
        if self.sqlite {
            "CAST(unixepoch('subsec') * 1000 AS BIGINT)"
        } else {
            "CAST(EXTRACT(EPOCH FROM clock_timestamp()) * 1000 AS BIGINT)"
        }
    }

    /// Adapter return commits the result, wake status and checkout release.
    /// A durable stop that committed first keeps its terminal result.
    pub async fn settle_heartbeat_execution(
        &self,
        run: &HeartbeatRun,
        status: HeartbeatRunStatus,
        result: &RunSettlement<'_>,
    ) -> StoreResult<HeartbeatRun> {
        let mut tx = self.begin_tree_write(run.company_id).await?;
        let clock = self.lease_clock();
        let released = sqlx::query(sqlx::AssertSqlSafe(format!(
            "{CLEAR_EXECUTION_LEASE} AND tree_executor_boot_id = ? AND tree_executor_lease_until > {clock}",
        )))
        .bind(run.company_id.to_string())
        .bind(run.id.to_string())
        .bind(execution_boot_id())
        .execute(&mut *tx)
        .await?;
        if released.rows_affected() == 0 {
            return Err(StoreError::Conflict(format!(
                "execution lease lost for run {}",
                run.id
            )));
        }
        let settled =
            Self::settle_run_on(&mut tx, run.id, run.company_id, status, result, true).await?;
        tx.commit().await?;
        Ok(settled)
    }

    /// Reap expired leases, or stale claims that never acquired a lease.
    pub async fn reap_stuck_runs(&self, older_than_seconds: i64) -> StoreResult<u64> {
        let cutoff = fmt_time(now() - time::Duration::seconds(older_than_seconds));
        let clock = self.lease_clock();
        let scope = process_scope();
        let reapable = format!(
            "((tree_executor_boot_id IS NULL AND status = 'running' AND started_at < ?) OR \
               (tree_executor_boot_id IS NOT NULL AND tree_executor_lease_until <= {clock}))",
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT id, company_id, tree_executor_boot_id, tree_executor_lease_until, \
                    tree_executor_scope, tree_executor_group, tree_executor_group_start_time, \
                    invocation_source, \
                    (SELECT a.adapter_type FROM agents a WHERE a.id = heartbeat_runs.agent_id) AS adapter \
             FROM heartbeat_runs WHERE {reapable}",
        )))
        .bind(&cutoff)
        .fetch_all(&self.pool)
        .await?;
        let mut reaped = 0;
        let mut delayed = HashSet::new();
        for row in rows {
            let run_id = parse_uuid("id", &text(&row, "id")?)?;
            let group = opt_int(&row, "tree_executor_group")?;
            let start_time = opt_int(&row, "tree_executor_group_start_time")?;
            let recorded_scope = opt_text(&row, "tree_executor_scope")?;
            if recorded_scope.is_some()
                && recorded_scope == scope
                && let (Some(group), Some(start_time)) = (group, start_time)
                && process_group_leader(group) == Some((true, start_time))
            {
                delayed.insert(run_id);
                continue;
            }
            let company_id = parse_uuid("company_id", &text(&row, "company_id")?)?;
            let boot_id = opt_text(&row, "tree_executor_boot_id")?;
            // Else whoever works on it could go on beside the next one.
            let is_over = boot_id.is_some()
                && text(&row, "invocation_source")? != "checkout"
                && match (&recorded_scope, &scope) {
                    (Some(then), Some(now)) => {
                        then == now || (self.sqlite && boot_of(then) != boot_of(now))
                    }
                    (None, Some(_)) => {
                        let adapter = opt_text(&row, "adapter")?.unwrap_or_default();
                        group.is_none() && runs_here(&adapter)
                    }
                    (_, None) => false,
                };
            let reason = if boot_id.is_some() {
                "execution lease expired"
            } else {
                "orphaned: server restarted during run"
            };
            let mut tx = self.begin_tree_write(company_id).await?;
            let released = sqlx::query(sqlx::AssertSqlSafe(format!(
                "{CLEAR_EXECUTION_LEASE} AND {reapable} AND COALESCE(tree_executor_boot_id, '') = ? \
                 AND COALESCE(tree_executor_lease_until, 0) = ? AND COALESCE(tree_executor_group, 0) = ? \
                 AND COALESCE(tree_executor_scope, '') = ? \
                 AND COALESCE(tree_executor_group_start_time, -1) = ?",
            )))
            .bind(company_id.to_string())
            .bind(run_id.to_string())
            .bind(&cutoff)
            .bind(boot_id.unwrap_or_default())
            .bind(opt_int(&row, "tree_executor_lease_until")?.unwrap_or(0))
            .bind(group.unwrap_or(0))
            .bind(recorded_scope.unwrap_or_default())
            .bind(start_time.unwrap_or(-1))
            .execute(&mut *tx)
            .await?;
            if released.rows_affected() == 0 {
                continue;
            }
            Self::settle_run_on(
                &mut tx,
                run_id,
                company_id,
                HeartbeatRunStatus::Failed,
                &RunSettlement {
                    error: Some(reason),
                    ended: is_over.then_some(super::run_retries::Ended::Restarted("process_lost")),
                    ..Default::default()
                },
                true,
            )
            .await?;
            tx.commit().await?;
            reaped += 1;
        }
        let mut previous = self
            .watchdog_delayed_runs
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        for run_id in delayed.difference(&previous) {
            tracing::warn!(%run_id, "expired execution lease is still held by a live local process leader");
        }
        *previous = delayed;
        Ok(reaped)
    }
}
