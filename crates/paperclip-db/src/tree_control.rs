//! Company-scoped issue tree control and heartbeat admission.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::str::FromStr;

use paperclip_domain::{HeartbeatRun, HeartbeatRunStatus, IssueStatus, new_id, now};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::any::AnyRow;
use sqlx::{Any, AnyConnection, Transaction};
use uuid::Uuid;

use super::{
    Store, StoreError, StoreResult, WakeupInput, fmt_time, int, opt_json, opt_text, opt_uuid,
    parse_uuid, text,
};

pub const ISSUE_PAUSED: &str = "issue_paused";
const PAUSE_CANCEL_REASON: &str = "Cancelled because issue is held by an active subtree pause hold";
const TREE_CANCEL_REASON: &str = "Cancelled by a board operator's subtree cancel";
const WAKE_DEFERRED_ACTION: &str = "issue.tree_hold_wakeup_deferred";
const RESUME_REASON: &str = "issue_tree_resumed";
const RESTORE_REASON: &str = "issue_tree_restored";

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
    checkout_run_id: Option<Uuid>,
    execution_run_id: Option<Uuid>,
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
         i.assignee_user_id, i.checkout_run_id, i.execution_run_id, i.conversation_agent_id \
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
                checkout_run_id: opt_uuid(&row, "checkout_run_id")?,
                execution_run_id: opt_uuid(&row, "execution_run_id")?,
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

pub(super) async fn active_pause(
    conn: &mut AnyConnection,
    company_id: Uuid,
    issue_id: Uuid,
) -> StoreResult<Option<TreePauseGate>> {
    let rows = sqlx::query(
        "WITH RECURSIVE chain(id, parent_id) AS ( \
         SELECT id, parent_id FROM issues WHERE company_id = ? AND id = ? \
         AND EXISTS (SELECT 1 FROM issue_tree_holds WHERE company_id = ? AND mode = 'pause' AND status = 'active') \
         UNION SELECT i.id, i.parent_id FROM issues i JOIN chain c ON i.id = c.parent_id WHERE i.company_id = ? \
         ) \
         SELECT c.id, c.parent_id, h.id AS hold_id, h.reason, h.release_policy \
         FROM chain c LEFT JOIN issue_tree_holds h ON h.company_id = ? AND h.root_issue_id = c.id \
         AND h.mode = 'pause' AND h.status = 'active' \
         ORDER BY h.created_at, h.id",
    )
    .bind(company_id.to_string())
    .bind(issue_id.to_string())
    .bind(company_id.to_string())
    .bind(company_id.to_string())
    .bind(company_id.to_string())
    .fetch_all(conn)
    .await?;
    let mut chain = HashMap::with_capacity(rows.len());
    for row in rows {
        let id = parse_uuid("id", &text(&row, "id")?)?;
        // Rows are oldest first; the most recent duplicate owns suppression.
        let hold = if let Some(hold_id) = opt_uuid(&row, "hold_id")? {
            Some(TreePauseGate {
                hold_id,
                root_issue_id: id,
                issue_id,
                is_root: id == issue_id,
                mode: TreeMode::Pause,
                reason: opt_text(&row, "reason")?,
                release_policy: read_policy(&row)?,
            })
        } else {
            None
        };
        chain.insert(id, (opt_uuid(&row, "parent_id")?, hold));
    }
    let mut current = Some(issue_id);
    while let Some(id) = current {
        let Some((parent, hold)) = chain.remove(&id) else {
            break;
        };
        if hold.is_some() {
            return Ok(hold);
        }
        current = parent;
    }
    Ok(None)
}

fn interaction_comment(payload: &Value, issue_id: Uuid) -> Option<Uuid> {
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
    let (Some("user" | "board"), Some(actor_id), Some(comment_id)) =
        (actor_type, actor_id, interaction_comment(payload, issue_id))
    else {
        return Ok(false);
    };
    Ok(sqlx::query_scalar::<_, String>(
        "SELECT id FROM issue_comments WHERE company_id = ? AND issue_id = ? AND id = ? \
         AND author_user_id = ? AND author_agent_id IS NULL AND deleted_at IS NULL",
    )
    .bind(company_id.to_string())
    .bind(issue_id.to_string())
    .bind(comment_id.to_string())
    .bind(actor_id)
    .fetch_optional(conn)
    .await?
    .is_some())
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

pub(super) async fn run_pause_gate(
    conn: &mut AnyConnection,
    run: &HeartbeatRun,
    issue_id: Uuid,
) -> StoreResult<Option<TreePauseGate>> {
    let Some(gate) = active_pause(conn, run.company_id, issue_id).await? else {
        return Ok(None);
    };
    if verified_run_interaction(conn, run, issue_id).await? {
        Ok(None)
    } else {
        Ok(Some(gate))
    }
}

async fn verified_run_interaction(
    conn: &mut AnyConnection,
    run: &HeartbeatRun,
    issue_id: Uuid,
) -> StoreResult<bool> {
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
        && verified_interaction(
            conn,
            run.company_id,
            issue_id,
            &payload,
            opt_text(&receipt, "requested_by_actor_type")?.as_deref(),
            opt_text(&receipt, "requested_by_actor_id")?.as_deref(),
        )
        .await?
    {
        return Ok(true);
    }
    Ok(false)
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

async fn interrupt_run(
    conn: &mut AnyConnection,
    company_id: Uuid,
    run_id: Uuid,
    pause_id: Option<Uuid>,
    reason: &str,
    stamp: &str,
) -> StoreResult<bool> {
    let outcome = sqlx::query(
        "UPDATE heartbeat_runs SET status = 'cancelled', error = ?, error_code = ?, tree_pause_hold_id = ?, \
         run_token_hash = NULL, run_token_expires_at = NULL, finished_at = ?, updated_at = ? \
         WHERE company_id = ? AND id = ? AND status IN ('queued', 'running', 'scheduled_retry')",
    )
    .bind(reason)
    .bind(pause_id.map(|_| ISSUE_PAUSED))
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

async fn clear_stopped_run_locks(
    conn: &mut AnyConnection,
    company_id: Uuid,
    run_id: Uuid,
    stamp: &str,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE issues SET checkout_run_id = NULL, execution_run_id = NULL, execution_locked_at = NULL, updated_at = ? \
         WHERE company_id = ? AND (checkout_run_id = ? OR execution_run_id = ?) \
           AND EXISTS (SELECT 1 FROM heartbeat_runs r WHERE r.id = ? AND r.company_id = ? \
                       AND r.status = 'cancelled' AND r.tree_executor_active = 0)",
    )
    .bind(stamp)
    .bind(company_id.to_string())
    .bind(run_id.to_string())
    .bind(run_id.to_string())
    .bind(run_id.to_string())
    .bind(company_id.to_string())
    .execute(conn)
    .await?;
    Ok(())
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
    root_id: Uuid,
    tree: &[TreeIssue],
) -> StoreResult<Vec<PreviewRun>> {
    let lock_owner: HashMap<_, _> = tree
        .iter()
        .flat_map(|issue| {
            [issue.checkout_run_id, issue.execution_run_id]
                .into_iter()
                .flatten()
                .map(|id| (id, issue.id))
        })
        .collect();
    let issue_ids: HashSet<_> = tree.iter().map(|issue| issue.id).collect();
    let query = subtree_query!(
        "SELECT r.id, r.agent_id, r.issue_id, r.context_snapshot, r.scope_kind, \
         r.status, r.started_at, r.created_at FROM heartbeat_runs r WHERE r.company_id = ? \
         AND r.status IN ('queued', 'running', 'scheduled_retry') AND ( \
         r.issue_id IN (SELECT id FROM subtree) \
         OR r.id IN (SELECT i.checkout_run_id FROM issues i JOIN subtree s ON i.id = s.id) \
         OR r.id IN (SELECT i.execution_run_id FROM issues i JOIN subtree s ON i.id = s.id) \
         OR (r.issue_id IS NULL AND r.scope_kind = 'issue') \
         ) ORDER BY r.created_at, r.id"
    );
    let rows = sqlx::query(query)
        .bind(company_id.to_string())
        .bind(root_id.to_string())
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
            .or_else(|| lock_owner.get(&id).copied());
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

async fn active_member_holds(
    conn: &mut AnyConnection,
    company_id: Uuid,
    root_id: Uuid,
) -> StoreResult<HashMap<Uuid, Vec<(Uuid, TreeMode)>>> {
    let query = subtree_query!(
        "SELECT m.issue_id, h.id, h.mode FROM issue_tree_hold_members m \
         JOIN subtree s ON m.issue_id = s.id \
         JOIN issue_tree_holds h ON h.company_id = m.company_id AND h.id = m.hold_id \
         WHERE m.company_id = ? AND h.status = 'active' ORDER BY h.created_at, h.id"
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
        holds.entry(issue_id).or_default().push((
            parse_uuid("id", &text(&row, "id")?)?,
            text(&row, "mode")?.parse()?,
        ));
    }
    Ok(holds)
}

async fn cancel_snapshots(
    conn: &mut AnyConnection,
    company_id: Uuid,
    root_id: Uuid,
) -> StoreResult<(Vec<Uuid>, HashMap<Uuid, IssueStatus>)> {
    let holds = list_holds_on(
        conn,
        company_id,
        root_id,
        Some(HoldStatus::Active),
        Some(TreeMode::Cancel),
    )
    .await?;
    let mut snapshots = HashMap::new();
    for hold in &holds {
        for member in load_members(conn, company_id, hold.id).await? {
            if !member.skipped {
                snapshots.insert(member.issue_id, member.issue_status);
            }
        }
    }
    Ok((holds.into_iter().map(|hold| hold.id).collect(), snapshots))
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

fn preview_agents(issues: &[PreviewIssue], mode: TreeMode) -> Vec<PreviewAgent> {
    let mut agents = BTreeMap::new();
    for issue in issues.iter().filter(|issue| !issue.skipped) {
        let run_agent = issue.active_run.as_ref().map(|run| run.agent_id);
        let mut targets = BTreeSet::new();
        if mode != TreeMode::Resume || resume_executable(issue.status) {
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
        let idle: BTreeSet<_> = issues
            .iter()
            .filter(|issue| {
                !issue.skipped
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
    tree: &[TreeIssue],
    cancel_snapshots: &HashMap<Uuid, IssueStatus>,
) -> StoreResult<TreePreview> {
    let mut active_runs = active_runs(conn, company_id, root_id, tree).await?;
    let mut first_run_by_issue = HashMap::new();
    for run in &active_runs {
        first_run_by_issue
            .entry(run.issue_id)
            .or_insert_with(|| run.clone());
    }
    active_runs.sort_by_key(|run| (run.issue_id, run.id));
    let mut holds = active_member_holds(conn, company_id, root_id).await?;
    let mut pause_roots = HashSet::new();
    if matches!(mode, TreeMode::Pause | TreeMode::Resume) {
        pause_roots.extend(
            pause_holds_in_tree(conn, company_id, root_id)
                .await?
                .into_iter()
                .map(|hold| hold.root_issue_id),
        );
        if active_pause(conn, company_id, root_id).await?.is_some() {
            pause_roots.insert(root_id);
        }
    }
    let mut covered = HashSet::new();
    let mut counts_by_status = BTreeMap::new();
    let mut issues = Vec::with_capacity(tree.len());
    // The breadth-first walk lets each child inherit its parent's coverage
    // without probing every ancestor again for every member.
    for issue in tree {
        let scoped = holds.remove(&issue.id).unwrap_or_default();
        let currently_held = pause_roots.contains(&issue.id)
            || issue
                .parent_id
                .is_some_and(|parent| covered.contains(&parent));
        if currently_held {
            covered.insert(issue.id);
        }
        let pause_held = currently_held || scoped.iter().any(|(_, mode)| *mode == TreeMode::Pause);
        let skip_reason = skip_reason(
            mode,
            issue.status,
            pause_held,
            cancel_snapshots.get(&issue.id).copied(),
        );
        *counts_by_status.entry(issue.status.as_str()).or_insert(0) += 1;
        issues.push(PreviewIssue {
            id: issue.id,
            identifier: issue.identifier.clone(),
            title: issue.title.clone(),
            status: issue.status,
            parent_id: issue.parent_id,
            depth: issue.depth,
            assignee_agent_id: issue.assignee_agent_id,
            assignee_user_id: issue.assignee_user_id.clone(),
            active_run: first_run_by_issue.remove(&issue.id),
            active_hold_ids: scoped.into_iter().map(|(id, _)| id).collect(),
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
    let affected_agents = preview_agents(&issues, mode);
    let warnings = preview_warnings(&issues, &active_runs, mode);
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
    for issue in &preview.issues {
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
        .bind(issue.parent_id.map(|id| id.to_string()))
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

async fn cancel_unclaimed_wakes(
    conn: &mut AnyConnection,
    company_id: Uuid,
    hold_id: Uuid,
    root_id: Uuid,
    tree: &[TreeIssue],
    reason: &str,
    stamp: &str,
) -> StoreResult<()> {
    let issue_ids: HashSet<_> = tree.iter().map(|issue| issue.id).collect();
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
            audit(
                conn,
                company_id,
                issue_id,
                "system",
                "system",
                WAKE_DEFERRED_ACTION,
                &json!({
                    "holdId": hold_id, "rootIssueId": root_id, "wakeupRequestId": wake_id,
                    "agentId": text(&row, "agent_id")?, "previousReason": opt_text(&row, "reason")?,
                }),
                stamp,
            )
            .await?;
        }
    }
    Ok(())
}

async fn cancel_statuses(
    conn: &mut AnyConnection,
    preview: &TreePreview,
    stamp: &str,
) -> StoreResult<Vec<Uuid>> {
    let mut cancelled = Vec::new();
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
            sqlx::query(
                "UPDATE issue_thread_interactions SET status = 'expired', updated_at = ? \
                 WHERE company_id = ? AND issue_id = ? AND status = 'pending'",
            )
            .bind(stamp)
            .bind(preview.company_id.to_string())
            .bind(issue.id.to_string())
            .execute(&mut *conn)
            .await?;
        }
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
                     AND r.status = 'cancelled' AND r.tree_executor_active = 1)",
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
) -> StoreResult<BTreeSet<Uuid>> {
    let mut issues: BTreeSet<Uuid> = load_members(conn, hold.company_id, hold.id)
        .await?
        .into_iter()
        .map(|member| member.issue_id)
        .collect();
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
    .fetch_all(conn)
    .await?;
    for row in rows {
        let canonical = opt_uuid(&row, "issue_id")?;
        issues.extend(canonical.or(legacy_issue_id(&row, canonical)?));
    }
    Ok(issues)
}

struct ResumeRun {
    id: Uuid,
    hold_id: Uuid,
}

async fn owed_resume(
    conn: &mut AnyConnection,
    company_id: Uuid,
    issue_id: Uuid,
    agent_id: Uuid,
) -> StoreResult<Option<ResumeRun>> {
    // Canonical Rust runs carry issue_id. Keep the fallback for migrated or
    // older issue-scoped runs which carry the issue only in their snapshot.
    let canonical = sqlx::query(
        "SELECT id, agent_id, status, tree_pause_hold_id, tree_pause_resumed_at, created_at \
         FROM heartbeat_runs WHERE company_id = ? AND issue_id = ? ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(company_id.to_string())
    .bind(issue_id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    let cutoff = canonical
        .as_ref()
        .map(|row| text(row, "created_at"))
        .transpose()?;
    let legacy = sqlx::query(
        "SELECT id, agent_id, status, context_snapshot, scope_kind, tree_pause_hold_id, tree_pause_resumed_at, created_at \
         FROM heartbeat_runs WHERE company_id = ? AND issue_id IS NULL AND scope_kind = 'issue' \
           AND (CAST(? AS TEXT) IS NULL OR created_at >= ?) ORDER BY created_at DESC, id DESC",
    )
    .bind(company_id.to_string())
    .bind(cutoff.as_deref())
    .bind(cutoff.as_deref())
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
        && opt_uuid(&row, "agent_id")? == Some(agent_id)
        && text(&row, "status")? == "cancelled"
        && opt_text(&row, "tree_pause_resumed_at")?.is_none()
        && let Some(hold_id) = opt_uuid(&row, "tree_pause_hold_id")?
    {
        return Ok(Some(ResumeRun {
            id: parse_uuid("id", &text(&row, "id")?)?,
            hold_id,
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
         AND r.issue_id = i.id AND r.status IN ('queued', 'running', 'scheduled_retry'))",
    )
    .bind(company_id.to_string())
    .bind(issue_id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let status = issue_status(&text(&row, "status")?)?;
    if (!restoring && !resume_executable(status))
        || status.is_terminal()
        || active_pause(conn, company_id, issue_id).await?.is_some()
    {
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
    pub(super) async fn begin_tree_write(
        &self,
        company_id: Uuid,
    ) -> StoreResult<Transaction<'_, Any>> {
        if self.sqlite {
            return Ok(self.pool.begin_with("BEGIN IMMEDIATE").await?);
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

    pub async fn preview_issue_tree_control(
        &self,
        company_id: Uuid,
        root_id: Uuid,
        mode: TreeMode,
        policy: Option<ReleasePolicy>,
        user_id: &str,
    ) -> StoreResult<TreePreview> {
        let mut tx = self.begin_tree_write(company_id).await?;
        let tree = tree_issues(&mut tx, company_id, root_id).await?;
        let snapshots = if mode == TreeMode::Restore {
            cancel_snapshots(&mut tx, company_id, root_id).await?.1
        } else {
            HashMap::new()
        };
        let preview = preview_on(
            &mut tx,
            company_id,
            root_id,
            mode,
            policy.unwrap_or_default(),
            &tree,
            &snapshots,
        )
        .await?;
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
        user_id: &str,
    ) -> StoreResult<TreeHoldCreated> {
        options.require_supported_policy()?;
        let mut tx = self.begin_tree_write(company_id).await?;
        let tree = tree_issues(&mut tx, company_id, root_id).await?;
        if mode == TreeMode::Cancel && tree[0].conversation_agent_id.is_some() {
            return Err(StoreError::TreeControlInvalid(
                "Stop the active reply instead of cancelling the persistent conversation".into(),
            ));
        }
        let (cancel_hold_ids, snapshots) = if mode == TreeMode::Restore {
            cancel_snapshots(&mut tx, company_id, root_id).await?
        } else {
            (Vec::new(), HashMap::new())
        };
        let preview = preview_on(
            &mut tx,
            company_id,
            root_id,
            mode,
            options.release_policy.clone().unwrap_or_default(),
            &tree,
            &snapshots,
        )
        .await?;
        let hold_id = new_id();
        let stamp = fmt_time(now());
        insert_snapshot(
            &mut tx,
            hold_id,
            &preview,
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
                    if interrupt_run(&mut tx, company_id, run.id, pause_id, reason, &stamp).await? {
                        interrupted_run_ids.push(run.id);
                        audit(&mut tx, company_id, run.issue_id, "user", user_id, "issue.tree_hold_run_interrupted", &json!({
                            "holdId": hold_id, "rootIssueId": root_id, "runId": run.id, "mode": mode,
                        }), &stamp).await?;
                    }
                }
                cancel_unclaimed_wakes(
                    &mut tx, company_id, hold_id, root_id, &tree, reason, &stamp,
                )
                .await?;
                if mode == TreeMode::Cancel {
                    let ids = cancel_statuses(&mut tx, &preview, &stamp).await?;
                    audit(&mut tx, company_id, root_id, "user", user_id, "issue.tree_cancel_status_updated", &json!({
                        "holdId": hold_id, "cancelledIssueIds": ids, "cancelledIssueCount": ids.len(),
                    }), &stamp).await?;
                }
            }
            TreeMode::Resume => {
                let pauses = pause_holds_in_tree(&mut tx, company_id, root_id).await?;
                let ids: Vec<_> = pauses.iter().map(|hold| hold.id).collect();
                let release_reason = options
                    .reason
                    .as_deref()
                    .unwrap_or("Subtree resume applied.");
                let mut candidates = BTreeSet::new();
                for pause in pauses {
                    mark_released(&mut tx, company_id, pause.id, user_id, Some(release_reason), None, Some(&json!({
                        "resumedByResumeHoldId": hold_id, "resumeHoldMode": "tree_resume", "resumedPauseHoldId": pause.id,
                    })), &stamp).await?;
                    candidates.extend(collect_resume_candidates(&mut tx, &pause).await?);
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
                        candidates,
                        explicit: BTreeSet::new(),
                    },
                )
                .await?;
                resumed_pause_hold_ids = Some(ids);
            }
            TreeMode::Restore => {
                let restored = restore_statuses(&mut tx, &preview, &snapshots, &stamp).await?;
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
        hold.members = Some(load_members(&mut tx, company_id, hold_id).await?);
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
        user_id: &str,
    ) -> StoreResult<TreeHold> {
        options.require_supported_policy()?;
        let mut tx = self.begin_tree_write(company_id).await?;
        let hold = load_hold(&mut tx, company_id, hold_id).await?;
        if hold.root_issue_id != root_id {
            return Err(StoreError::TreeControlInvalid(
                "Issue tree hold does not belong to the requested root issue".into(),
            ));
        }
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
        let members = load_members(&mut tx, company_id, hold_id).await?;
        audit(&mut tx, company_id, root_id, "user", user_id, "issue.tree_hold_released", &json!({
            "holdId": hold_id, "mode": hold.mode, "reason": options.reason, "memberCount": members.len(),
        }), &stamp).await?;
        if hold.mode == TreeMode::Pause {
            let explicit = if options.wake_agents() {
                members.iter().map(|member| member.issue_id).collect()
            } else {
                BTreeSet::new()
            };
            let candidates = collect_resume_candidates(&mut tx, &hold).await?;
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
            let Some(agent_id) = resume_target(conn, work.company_id, issue_id, restoring).await?
            else {
                continue;
            };
            let owed = if restoring {
                None
            } else {
                owed_resume(conn, work.company_id, issue_id, agent_id).await?
            };
            if owed.is_none() && !work.explicit.contains(&issue_id) {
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
                .await?;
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
    ) -> StoreResult<(HeartbeatRun, Option<TreePauseGate>)> {
        let mut tx = self.begin_tree_write(run.company_id).await?;
        let mut current = Self::get_run_on(&mut *tx, run.id).await?;
        let mut interaction_hold = None;
        let issue_id = run_issue_id(&mut tx, &current).await?;
        if current.status == HeartbeatRunStatus::Running
            && let Some(issue_id) = issue_id
            && let Some(gate) = active_pause(&mut tx, current.company_id, issue_id).await?
        {
            if verified_run_interaction(&mut tx, &current, issue_id).await? {
                interaction_hold = Some(gate);
            } else {
                suppress_run(&mut tx, &current, &gate).await?;
                current = Self::get_run_on(&mut *tx, run.id).await?;
            }
        }
        if current.status == HeartbeatRunStatus::Running
            && let Some(issue_id) = issue_id
        {
            let marked = sqlx::query(
                "UPDATE heartbeat_runs SET tree_executor_active = 1 WHERE id = ? AND company_id = ? AND status = 'running' \
                 AND EXISTS (SELECT 1 FROM issues i WHERE i.company_id = heartbeat_runs.company_id AND i.id = ? \
                    AND i.checkout_run_id = heartbeat_runs.id AND i.execution_run_id = heartbeat_runs.id)",
            )
            .bind(run.id.to_string())
            .bind(run.company_id.to_string())
            .bind(issue_id.to_string())
            .execute(&mut *tx)
            .await?;
            if marked.rows_affected() == 0 {
                current = Self::get_run_on(&mut *tx, run.id).await?;
                if current.status == HeartbeatRunStatus::Running {
                    return Err(StoreError::Conflict(format!(
                        "run {} lost its issue checkout before execution",
                        run.id
                    )));
                }
            }
        }
        tx.commit().await?;
        Ok((current, interaction_hold))
    }

    /// A worker calls this after the adapter returns, including cancellation.
    /// A replacement may claim the checkout only after this acknowledgment.
    pub async fn finish_heartbeat_execution(&self, run: &HeartbeatRun) -> StoreResult<()> {
        let mut tx = self.begin_tree_write(run.company_id).await?;
        sqlx::query(
            "UPDATE heartbeat_runs SET tree_executor_active = 0 WHERE company_id = ? AND id = ?",
        )
        .bind(run.company_id.to_string())
        .bind(run.id.to_string())
        .execute(&mut *tx)
        .await?;
        clear_stopped_run_locks(&mut tx, run.company_id, run.id, &fmt_time(now())).await?;
        tx.commit().await?;
        Ok(())
    }
}
