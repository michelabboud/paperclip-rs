//! Issues, comments, costs, activity, and dashboard routes.
//!
//! Company-scoped paths gate through [`Actor::require_company`]; by-id
//! paths fetch first, then answer 404 to a cross-company agent (never a
//! 403 existence oracle).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::str::FromStr;

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use paperclip_db::channel_posts::{NewPost, Posted};
use paperclip_db::channels::ChannelRef;
use paperclip_db::program_changes::ProgramChange;
use paperclip_db::task_batches::{BatchMade, BatchOnce, BatchTasks};
use paperclip_db::task_blockers::TaskStop;
use paperclip_db::task_claims::Expected;
use paperclip_db::task_workspace::TaskWorkspaceChange;
use paperclip_db::tree_control::TreeControlActor;
use paperclip_db::{IssueCreator, IssueUpdate, NewComment, NewIssue, StoreError};
use paperclip_domain::{
    CostEvent, CostStatus, HeartbeatRunStatus, Issue, IssuePriority, IssueStatus, new_id, now,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource, sha256_hex};
use crate::error::ApiError;
use crate::routes_agent_instructions::{parsed, said};
use crate::routes_attachments::{files_in, forget_files};
use crate::routes_inbox_agent_policy::inbox_target;
use crate::routes_mcp4::sync_reference_source;
use crate::routes_privacy::note_change;
use crate::routes_program_posts::{answer_view, asked, event_actor};
use crate::routes_program_tasks;
use crate::routes_task_handling;
use crate::services::agent_files::to_the_end;
use crate::services::authorization::{
    blank_hidden_references, blank_hidden_runs, issue_readable, read_scope,
    redact_issue_references, require_read_scope, require_readable_issue, require_readable_run,
    retain_readable_issues,
};
use crate::services::new_tasks;
use crate::services::post_schemas::{checked_blocks, in_words, said_blocks};
use crate::services::program_labels;
use crate::services::programs::{Caller, Program, scope_denied};
use crate::services::task_blockers::{self, Blockers};
use crate::services::task_data::{self, ChangedData, NewData};
use crate::services::task_giving::Given;
use crate::services::task_unblocking::{self, Unblock};
use crate::services::task_watchdogs::WatchdogBody;
use crate::services::trust_preset::{
    IssueTrustContext, WriteTrust, resolve_document_write_source_trust,
};
use crate::services::workspace_policy::{self, SentWorkspace, task_workspace_change};
use crate::services::{heartbeat, task_giving, task_monitors, task_wakes, task_watchdogs};
use paperclip_db::board_events::{ANSWERED_SINCE, ProgramComment};
use paperclip_db::new_tasks::{MadeOnce, NewTitle, Once, Titling};

type HandlerResult = Result<Response, ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/issues",
            get(list_issues).post(create_issue),
        )
        .route(
            "/api/issues/{ref}",
            get(get_issue).patch(patch_issue).delete(delete_issue),
        )
        .route("/api/issues/{id}/title", put(put_issue_title))
        .route("/api/issues/{id}/monitor/check-now", post(check_monitor))
        .route("/api/issues/{id}/children", post(create_child_issue))
        .route("/api/issues/{id}/checkout", post(checkout_issue))
        .route("/api/issues/{id}/release", post(release_issue))
        .route(
            "/api/issues/{id}/comments",
            get(list_comments).post(create_comment),
        )
        .route(
            "/api/issues/{id}/comments/{commentId}",
            get(get_comment).delete(delete_comment),
        )
        .route(
            "/api/issues/{id}/admin/force-release",
            post(force_release_issue),
        )
        .route("/api/companies/{cid}/costs/summary", get(cost_summary))
        .route(
            "/api/companies/{cid}/costs/by-user",
            get(company_costs_by_user),
        )
        .route(
            "/api/companies/{cid}/costs/data-quality",
            get(company_cost_data_quality),
        )
        .route("/api/companies/{cid}/costs/by-agent", get(costs_by_agent))
        // Phase 9 Tier B1 breakdown reads (board-only; legacy routes
        // above keep their exact gates/shapes).
        .route(
            "/api/companies/{cid}/costs/by-agent-model",
            get(costs_by_agent_model),
        )
        .route(
            "/api/companies/{cid}/costs/by-provider",
            get(costs_by_provider),
        )
        .route("/api/companies/{cid}/costs/by-biller", get(costs_by_biller))
        .route(
            "/api/companies/{cid}/costs/by-project",
            get(costs_by_project),
        )
        .route(
            "/api/companies/{cid}/costs/window-spend",
            get(cost_window_spend),
        )
        .route(
            "/api/companies/{cid}/issues/{issueId}/cost-summary",
            get(issue_cost_summary),
        )
        .route("/api/issues/{id}/cost-summary", get(issue_cost_subtree))
        .route("/api/companies/{cid}/cost-events", post(create_cost_event))
        // Phase 10 Tier B2 finance events (board-only; migration
        // 0021). CLI finance verbs stay deferred loud.
        .route(
            "/api/companies/{cid}/finance-events",
            post(create_finance_event).get(list_finance_events_route),
        )
        .route(
            "/api/companies/{cid}/costs/finance-events",
            get(list_finance_events_route),
        )
        .route(
            "/api/companies/{cid}/costs/finance-summary",
            get(finance_summary),
        )
        .route(
            "/api/companies/{cid}/costs/finance-by-biller",
            get(finance_by_biller),
        )
        .route(
            "/api/companies/{cid}/costs/finance-by-kind",
            get(finance_by_kind),
        )
        .route(
            "/api/companies/{cid}/activity",
            get(list_activity).post(create_activity),
        )
        .route("/api/companies/{cid}/dashboard", get(dashboard))
        // Phase 13 T3 waves A+B (contract
        // `2026-12-09-phase13-contract.md`): diagnostics, activity
        // reads, recent-comments, presence.
        .route(
            "/api/issues/{ref}/diagnostics/blockers",
            get(blocker_diagnostics),
        )
        .route("/api/issues/{ref}/diagnostics/wakes", get(wake_diagnostics))
        .route(
            "/api/issues/{ref}/diagnostics/subtree",
            get(subtree_diagnostics),
        )
        .route("/api/issues/{ref}/activity", get(issue_activity))
        .route("/api/issues/{ref}/runs", get(issue_runs))
        .route("/api/issues/{ref}/context-usage", get(issue_context_usage))
        .route("/api/issues/{ref}/context/compact", post(compact_context))
        .route("/api/heartbeat-runs/{runId}/issues", get(issues_for_run))
        .route("/api/issues/{ref}/recent-comments", get(recent_comments))
        .route(
            "/api/issues/{id}/read",
            post(mark_issue_read).delete(mark_issue_unread),
        )
        .route(
            "/api/issues/{id}/inbox-archive",
            post(archive_issue_inbox).delete(unarchive_issue_inbox),
        )
}

// -- helpers ---------------------------------------------------------------

fn validation(message: impl Into<String>) -> ApiError {
    ApiError::validation(message)
}

fn json_response(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

async fn issue_response(
    state: &AppState,
    actor: &Actor,
    status: StatusCode,
    issue: &Issue,
) -> HandlerResult {
    Ok(json_response(
        status,
        issue_value(state, actor, issue).await?,
    ))
}

/// Show where a task is filed and what data it has.
fn show_data(value: &mut Value, data: Option<&Value>) {
    for (name, one) in data.and_then(Value::as_object).into_iter().flatten() {
        value[name] = one.clone();
    }
}

/// Show which labels of the company a task has.
pub(crate) fn show_labels(value: &mut Value, labels: Option<&Vec<Value>>) {
    let labels = labels.map(Vec::as_slice).unwrap_or_default();
    value["labelIds"] = labels.iter().map(|label| label["id"].clone()).collect();
    value["labels"] = json!(labels);
}

/// The labels of a task, for telling what changed.
async fn label_ids_of(state: &AppState, task: Uuid) -> Result<BTreeSet<String>, ApiError> {
    let mut labels = state.store.labels_of_tasks(&[task]).await?;
    let labels = labels.remove(&task).unwrap_or_default();
    let id = |label: &Value| label["id"].as_str().map(str::to_owned);
    Ok(labels.iter().filter_map(id).collect())
}

pub(crate) async fn issue_value(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
) -> Result<Value, ApiError> {
    let mut value = serde_json::to_value(issue)
        .map_err(|e| ApiError::internal(format!("issue serialize: {e}")))?;
    value["statusVersion"] = json!(state.store.status_version(issue.id).await?);
    let workspace = state.store.task_workspace(issue.id).await?;
    workspace_policy::show_on(&mut value, &workspace);
    let data = state.store.data_of_tasks(&[issue.id]).await?;
    show_data(&mut value, data.get(&issue.id));
    let labels = state.store.labels_of_tasks(&[issue.id]).await?;
    show_labels(&mut value, labels.get(&issue.id));
    let monitor = state.store.task_monitor(issue.id).await?;
    if monitor.as_ref().is_some_and(|monitor| monitor.is_scheduled) {
        // Whoever sends back what they see is to lose nothing of it.
        let policy = state.store.get_issue_execution_policy(issue.id).await?;
        value["executionPolicy"] = policy.unwrap_or(Value::Null);
    }
    task_monitors::show_on(&mut value, monitor.as_ref());
    let watchdog = state.store.task_watchdog(issue.id).await?;
    value["watchdog"] = json!(watchdog.map(|watchdog| watchdog.summary()));
    let store = &state.store;
    let asked = store.get_active_recovery_action(issue.company_id, issue.id);
    value["activeRecoveryAction"] = json!(asked.await?);
    redact_issue_references(
        &state.store,
        actor,
        issue.company_id,
        std::slice::from_mut(&mut value),
    )
    .await?;
    Ok(value)
}

/// `visibility` in a body: whether to make it private.
fn parse_private(value: Option<&str>) -> Result<Option<bool>, ApiError> {
    match value {
        None => Ok(None),
        Some("private") => Ok(Some(true)),
        Some("open") => Ok(Some(false)),
        Some(_) => Err(validation("visibility must be open or private")),
    }
}

fn parse_opt_uuid(value: &Option<String>, field: &str) -> Result<Option<Uuid>, ApiError> {
    match value {
        None => Ok(None),
        Some(raw) if raw.trim().is_empty() => Err(validation(format!("{field} must not be empty"))),
        Some(raw) => Uuid::parse_str(raw.trim())
            .map(Some)
            .map_err(|_| validation(format!("{field} must be a valid uuid"))),
    }
}

fn parse_status(raw: Option<&str>) -> Result<Option<IssueStatus>, ApiError> {
    let Some(raw) = raw else { return Ok(None) };
    let status = IssueStatus::from_str(raw.trim());
    status
        .map(Some)
        .map_err(|_| validation(format!("invalid status {raw:?}")))
}

fn parse_priority(value: &Option<String>) -> Result<IssuePriority, ApiError> {
    match value {
        None => Ok(IssuePriority::Medium),
        Some(raw) => IssuePriority::from_str(raw.trim())
            .map_err(|_| validation(format!("invalid priority {raw:?}"))),
    }
}

/// G: malformed path UUIDs answer 404, never axum's default 400.
fn path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))
}

pub(crate) fn board_user_id(actor: &Actor) -> String {
    match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => user_id.to_string(),
        _ => "local-board".to_owned(),
    }
}

/// Fetch by id; a foreign or unreadable task answers as a missing one.
pub(crate) async fn load_issue(
    state: &AppState,
    actor: &Actor,
    id: Uuid,
) -> Result<Issue, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let issue = state.store.get_issue(id).await.map_err(ApiError::from)?;
    require_readable_issue(&state.store, actor, issue).await
}

pub(crate) async fn load_issue_by_ref(
    state: &AppState,
    actor: &Actor,
    reference: &str,
) -> Result<Issue, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let issue = state
        .store
        .get_issue_by_ref(reference)
        .await
        .map_err(ApiError::from)?;
    require_readable_issue(&state.store, actor, issue).await
}

/// Agent-actor gate for PATCH / title: only the current agent assignee.
pub(crate) fn require_assignee_actor(actor: &Actor, issue: &Issue) -> Result<(), ApiError> {
    if let Actor::Agent { agent_id, .. } = actor
        && issue.assignee_agent_id != Some(*agent_id)
    {
        return Err(ApiError::forbidden(
            "only the assignee agent may modify this issue",
        ));
    }
    Ok(())
}

// -- request bodies --------------------------------------------------------

/// How many open tasks there can be below one (TS
/// `MAX_CHILD_ISSUES_CREATED_BY_HELPER`).
pub(crate) const MOST_CHILDREN: usize = 25;
const MOST_CRITERIA: usize = 20;
const LONGEST_TITLE: usize = 240;
const LONGEST_CRITERION: usize = 500;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateIssueBody {
    title: Option<String>,
    description: Option<String>,
    status: Option<String>,
    priority: Option<String>,
    project_id: Option<String>,
    goal_id: Option<String>,
    parent_id: Option<String>,
    assignee_agent_id: Option<String>,
    assignee_user_id: Option<String>,
    visibility: Option<String>,
    blocked_by_issue_ids: Option<Vec<String>>,
    #[serde(default, deserialize_with = "de_opt_opt_value")]
    project_workspace_id: Option<Option<Value>>,
    #[serde(default, deserialize_with = "de_opt_opt_value")]
    execution_workspace_preference: Option<Option<Value>>,
    #[serde(default, deserialize_with = "de_opt_opt_value")]
    execution_workspace_settings: Option<Option<Value>>,
    execution_workspace_id: Option<Value>,
    workspace_selection: Option<Value>,
    inherit_execution_workspace_from_issue_id: Option<Value>,
    /// Only for one below another: what it has to fulfill, which is added to
    /// its description, and whether the one above waits for it.
    acceptance_criteria: Option<Vec<String>>,
    #[serde(default)]
    block_parent_until_done: bool,
    watchdog: Option<WatchdogBody>,
    /// Who has to do what, when it begins as blocked.
    unblock_descriptor: Option<Unblock>,
    /// The plan that it begins with.
    initial_plan: Option<String>,
    /// Asked for again with the same, it is the same task.
    idempotency_key: Option<String>,
    /// Make it also when there is an open one with this title.
    #[serde(default)]
    allow_duplicate: bool,
    #[serde(flatten)]
    data: NewData,
}

/// A description with what has to be fulfilled (TS
/// `appendAcceptanceCriteriaToDescription`).
fn with_criteria(
    description: Option<String>,
    criteria: &[String],
) -> Result<Option<String>, ApiError> {
    let lines: Vec<&str> = criteria.iter().map(|one| one.trim()).collect();
    let is_wrong = |line: &&str| line.is_empty() || line.chars().count() > LONGEST_CRITERION;
    if lines.len() > MOST_CRITERIA || lines.iter().any(is_wrong) {
        return Err(validation(format!(
            "acceptanceCriteria can hold at most {MOST_CRITERIA} texts of 1 to \
             {LONGEST_CRITERION} characters"
        )));
    }
    if lines.is_empty() {
        return Ok(description);
    }
    let list = format!("## Acceptance Criteria\n\n- {}", lines.join("\n- "));
    let base = description.as_deref().map_or("", str::trim);
    Ok(Some(match base {
        "" => list,
        base => format!("{base}\n\n{list}"),
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PatchIssueBody {
    title: Option<String>,
    // With null, there is none from then on.
    #[serde(default, deserialize_with = "said")]
    description: Option<Option<String>>,
    priority: Option<String>,
    #[serde(default, deserialize_with = "said")]
    assignee_agent_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "said")]
    assignee_user_id: Option<Option<String>>,
    status: Option<String>,
    visibility: Option<String>,
    /// All it is to wait for, instead of what it waited for.
    blocked_by_issue_ids: Option<Vec<String>>,
    /// Something to say with it, with what a comment of its own can have.
    comment: Option<String>,
    comment_client_request_id: Option<String>,
    attachment_ids: Option<Vec<String>>,
    on_behalf_of_user_id: Option<String>,
    #[serde(default)]
    reopen: bool,
    #[serde(default)]
    resume: bool,
    #[serde(default)]
    interrupt: bool,
    // Phase 11 S1.5: absent `None` / null `Some(None)` (clear) /
    // value `Some(Some(..))`. Board-only (D2 pin). Plain derive
    // cannot distinguish absent from null for Option<Option<_>>
    // (serde_json maps null to the outer None), hence the custom
    // deserializer below.
    #[serde(default, deserialize_with = "de_opt_opt_value")]
    execution_policy: Option<Option<Value>>,
    #[serde(default, deserialize_with = "de_opt_opt_value")]
    project_workspace_id: Option<Option<Value>>,
    #[serde(default, deserialize_with = "de_opt_opt_value")]
    execution_workspace_preference: Option<Option<Value>>,
    #[serde(default, deserialize_with = "de_opt_opt_value")]
    execution_workspace_settings: Option<Option<Value>>,
    execution_workspace_id: Option<Value>,
    workspace_selection: Option<Value>,
    inherit_execution_workspace_from_issue_id: Option<Value>,
    /// Who has to do what so that it can go on. With null, nobody is named.
    #[serde(default, deserialize_with = "said")]
    unblock_descriptor: Option<Option<Unblock>>,
    #[serde(flatten)]
    data: ChangedData,
    /// The server changes it for others, who have rules of their own.
    #[serde(skip)]
    is_from_server: bool,
    /// Only if the task is still so.
    #[serde(skip)]
    expected: Expected,
    /// What only programs change.
    #[serde(skip)]
    program: Option<ProgramChange>,
}

/// Present-null → `Some(None)`; present value → `Some(Some(v))`;
/// absent field never reaches here (`#[serde(default)]` → `None`).
fn de_opt_opt_value<'de, D>(deserializer: D) -> Result<Option<Option<Value>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptOptVisitor;
    impl<'de> serde::de::Visitor<'de> for OptOptVisitor {
        type Value = Option<Option<Value>>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("null or a JSON value")
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Some(None))
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Some(None))
        }

        fn visit_some<D2: serde::Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            Value::deserialize(deserializer).map(|value| Some(Some(value)))
        }
    }
    deserializer.deserialize_option(OptOptVisitor)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TitleBody {
    title: Option<String>,
    /// Only while it has none that somebody chose.
    #[serde(default)]
    only_if_provisional: bool,
    idempotency_key: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckoutBody {
    agent_id: Option<String>,
    run_id: Option<String>,
    /// How the caller believes the task to be. Any way will do without it.
    expected_statuses: Option<Vec<IssueStatus>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReleaseBody {
    run_id: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CommentBody {
    body: Option<String>,
    attachment_ids: Option<Vec<String>>,
    client_request_id: Option<String>,
    run_id: Option<String>,
    on_behalf_of_user_id: Option<String>,
    /// Put a task that is closed or blocked back to work.
    #[serde(default)]
    reopen: bool,
    /// The same, and refused where that cannot be done.
    #[serde(default)]
    resume: bool,
    /// Stop what its agent does now, so that it hears this at once.
    #[serde(default)]
    interrupt: bool,
    /// Data that comes with it.
    schema_blocks: Option<Vec<Value>>,
    /// Labels, where a comment comes with a change.
    #[serde(skip)]
    labels: Option<BTreeMap<String, String>>,
    #[serde(flatten)]
    more: ProgramWords,
    /// Of `more`, once it is known who says it.
    #[serde(skip)]
    program: Option<ProgramComment>,
    /// Whoever says it may do nothing else, so the task stays as it is.
    #[serde(skip)]
    only_says: bool,
    /// Said by who has the task for now, and shows it.
    #[serde(skip)]
    is_on_claim: bool,
    /// Who is to hear of it hears of what it is said with.
    #[serde(skip)]
    is_quiet: bool,
    /// They asked for it before, and do not look at the task now.
    #[serde(skip)]
    is_later: bool,
}

/// What programs can say with a comment (P57).
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProgramWords {
    text: Option<String>,
    labels: Option<BTreeMap<String, String>>,
    kv_labels: Option<BTreeMap<String, String>>,
    /// The last comment they have seen, or `none`.
    after: Option<String>,
    after_comment_id: Option<String>,
    idempotency_key: Option<String>,
    internal: Option<bool>,
    blocks: Option<Vec<Value>>,
    schema: Option<Value>,
}

impl ProgramWords {
    fn is_there(&self) -> bool {
        self.text.is_some()
            || self.labels.is_some()
            || self.kv_labels.is_some()
            || self.after.is_some()
            || self.after_comment_id.is_some()
            || self.idempotency_key.is_some()
            || self.internal.is_some()
            || self.blocks.is_some()
            || self.schema.is_some()
    }
}

impl CommentBody {
    pub(crate) fn saying(text: String) -> Self {
        Self {
            body: Some(text),
            ..Self::default()
        }
    }

    /// What a program says when it ends its work on a task.
    pub(crate) fn on_claim(text: String, program: ProgramComment, is_on_claim: bool) -> Self {
        Self {
            program: Some(program),
            is_on_claim,
            ..Self::saying(text)
        }
    }

    /// Wakes nobody by itself.
    pub(crate) fn quietly(self) -> Self {
        Self {
            is_quiet: true,
            ..self
        }
    }
}

impl PatchIssueBody {
    /// Take out what is to be said along with the change.
    fn take_comment(&mut self) -> Result<Option<CommentBody>, ApiError> {
        let (files, asked) = (self.attachment_ids.take(), self.on_behalf_of_user_id.take());
        let id = self.comment_client_request_id.take();
        let labels = self.data.comment_kv_labels.take();
        let schema_blocks = self.data.comment_schema_blocks.take();
        let Some(text) = self.comment.take().filter(|text| !text.trim().is_empty()) else {
            for (is_there, why) in [
                (files.is_some(), "Attachment ids require a comment"),
                (
                    labels.is_some() || schema_blocks.is_some(),
                    "commentKvLabels and commentSchemaBlocks require a comment",
                ),
                (self.resume, "Follow-up intent requires a comment"),
                (
                    self.interrupt,
                    "Interrupt is only supported when posting a comment",
                ),
            ] {
                if is_there {
                    return Err(ApiError::bad_request(why));
                }
            }
            return Ok(None);
        };
        Ok(Some(CommentBody {
            body: Some(text),
            attachment_ids: files,
            client_request_id: id,
            run_id: None,
            on_behalf_of_user_id: asked,
            reopen: self.reopen,
            resume: self.resume,
            interrupt: self.interrupt,
            labels,
            schema_blocks,
            ..CommentBody::default()
        }))
    }

    /// Whether it changes nothing, once the comment is out.
    fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.description.is_none()
            && self.priority.is_none()
            && self.assignee_agent_id.is_none()
            && self.assignee_user_id.is_none()
            && self.status.is_none()
            && self.visibility.is_none()
            && self.blocked_by_issue_ids.is_none()
            && self.execution_policy.is_none()
            && self.unblock_descriptor.is_none()
            && self.program.is_none()
            && self.data.is_empty()
            && !self.changes_workspace()
    }

    fn changes_workspace(&self) -> bool {
        self.project_workspace_id.is_some()
            || self.execution_workspace_preference.is_some()
            || self.execution_workspace_settings.is_some()
            || self.execution_workspace_id.is_some()
            || self.workspace_selection.is_some()
            || self.inherit_execution_workspace_from_issue_id.is_some()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CostEventBody {
    amount_sub_cents: Option<i64>,
    amount_cents: Option<f64>,
    provider: Option<String>,
    model: Option<String>,
    biller: Option<String>,
    billing_type: Option<String>,
    goal_id: Option<String>,
    responsible_user_id: Option<String>,
    input_tokens: Option<i64>,
    cached_input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    agent_id: Option<String>,
    issue_id: Option<String>,
    project_id: Option<String>,
    idempotency_key: Option<String>,
    status: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivityBody {
    action: Option<String>,
    entity_type: Option<String>,
    entity_id: Option<String>,
    details: Option<Value>,
}

// -- issues ----------------------------------------------------------------

async fn list_issues(
    State(state): State<AppState>,
    caller: Caller,
    Path(cid): Path<String>,
    Query(query): Query<Vec<(String, String)>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    if routes_program_tasks::is_for_a_program(&caller, &query) {
        let told = routes_program_tasks::list(&state, &caller, cid, query).await?;
        return Ok(json_response(StatusCode::OK, told));
    }
    caller.actor.require_company(cid)?;
    let chosen = task_data::chosen(&state, &caller, cid, &asked(query.clone())).await?;
    let actor = caller.actor;
    let query: HashMap<String, String> = query.into_iter().collect();
    let status = match query.get("status") {
        Some(raw) => Some(
            IssueStatus::from_str(raw.trim())
                .map_err(|_| validation(format!("invalid status {raw:?}")))?,
        ),
        None => None,
    };
    let assignee = match query.get("assigneeAgentId") {
        Some(raw) => Some(
            Uuid::parse_str(raw.trim())
                .map_err(|_| validation("assigneeAgentId must be a valid uuid"))?,
        ),
        None => None,
    };
    let scope =
        read_scope(&actor).ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    let mut issues = state
        .store
        .list_readable_issues(cid, &scope, status, assignee, (None, chosen.with_channels))
        .await
        .map_err(ApiError::from)?;
    if let Some(chosen) = chosen.tasks {
        issues.retain(|issue| chosen.contains(&issue.id));
    }
    let ids: Vec<Uuid> = issues.iter().map(|issue| issue.id).collect();
    let data = state.store.data_of_tasks(&ids).await?;
    let labels = state.store.labels_of_tasks(&ids).await?;
    let mut values = Vec::with_capacity(issues.len());
    for issue in &issues {
        let mut value = serde_json::to_value(issue)
            .map_err(|e| ApiError::internal(format!("issue serialize: {e}")))?;
        show_data(&mut value, data.get(&issue.id));
        show_labels(&mut value, labels.get(&issue.id));
        values.push(value);
    }
    redact_issue_references(&state.store, &actor, cid, &mut values).await?;
    Ok(json_response(StatusCode::OK, Value::Array(values)))
}

/// Shared create path for company issues and children. `parent_id` in the
/// body is overridden by the caller when creating a child.
/// RS1 reference sync (Phase 9 contract section 5.2, L4 hooks):
/// resolve company identifiers server-side, extract targets with
/// L2's pure extractor, persist via the L1 replace op. Errors
/// propagate loud (mirrors the L2 document-hook posture).
async fn sync_issue_references(
    state: &AppState,
    company_id: Uuid,
    source_issue_id: Uuid,
    source_kind: &str,
    source_record_id: &str,
    text: &str,
) -> Result<(), ApiError> {
    let known = named_tasks(state, company_id).await?;
    let source = (source_kind, source_record_id);
    sync_references_to(state, &known, (company_id, source_issue_id), source, text).await
}

/// All tasks of a company by which they can be named in a text.
async fn named_tasks(state: &AppState, company: Uuid) -> Result<Vec<(Uuid, String)>, ApiError> {
    let issues = state.store.list_issues(company, None, None).await?;
    Ok(issues
        .into_iter()
        .filter_map(|issue| Some((issue.id, issue.identifier.filter(|name| !name.is_empty())?)))
        .collect())
}

async fn sync_references_to(
    state: &AppState,
    known: &[(Uuid, String)],
    (company_id, source_issue_id): (Uuid, Uuid),
    (source_kind, source_record_id): (&str, &str),
    text: &str,
) -> Result<(), ApiError> {
    let targets = crate::routes_mcp4::issue_references::extract_reference_targets(
        text,
        known,
        source_issue_id,
    );
    state
        .store
        .replace_issue_reference_mentions(
            company_id,
            source_issue_id,
            source_kind,
            source_record_id,
            None,
            &targets,
        )
        .await
        .map_err(ApiError::from)?;
    // W2-11: mirror external-object links for this source. Best
    // effort only; the reference sync above already succeeded.
    let external_source = match source_kind {
        "title" => Some(paperclip_db::external_objects::ExternalSource::Title),
        "description" => Some(paperclip_db::external_objects::ExternalSource::Description),
        "comment" => Uuid::parse_str(source_record_id)
            .ok()
            .map(paperclip_db::external_objects::ExternalSource::Comment),
        _ => None,
    };
    if let Some(source) = external_source {
        crate::routes_external_objects::sync_external_source_safely(
            state,
            company_id,
            source_issue_id,
            source,
        )
        .await;
    }
    Ok(())
}

pub(crate) async fn sync_issue_title_description(
    state: &AppState,
    issue: &Issue,
) -> Result<(), ApiError> {
    let known = named_tasks(state, issue.company_id).await?;
    sync_words_of(state, issue, &known).await
}

async fn sync_words_of(
    state: &AppState,
    issue: &Issue,
    known: &[(Uuid, String)],
) -> Result<(), ApiError> {
    let record = issue.id.to_string();
    let on = (issue.company_id, issue.id);
    let description = issue.description.as_deref().unwrap_or_default();
    for (kind, text) in [
        ("title", issue.title.as_str()),
        ("description", description),
    ] {
        sync_references_to(state, known, on, (kind, record.as_str()), text).await?;
    }
    Ok(())
}

/// What a task waits for steers other work.
pub(crate) fn refuse_to_block() -> ApiError {
    ApiError::forbidden("A run that is not trusted cannot decide what a task waits for")
}

pub(crate) fn refuse_to_resume() -> ApiError {
    ApiError::forbidden("A run that is not trusted cannot reopen or resume tasks")
}

/// Refuse what a run without trust may not do to a task.
pub(crate) async fn require_trust_of(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    refused: fn() -> ApiError,
) -> Result<(), ApiError> {
    let place = (issue.id, issue.project_id);
    task_giving::require_trust(state, actor, issue.company_id, place, refused).await
}

async fn create_issue_inner(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    parent_override: Option<Uuid>,
    body: CreateIssueBody,
) -> HandlerResult {
    let key = new_tasks::creation_key(body.idempotency_key.as_deref())?;
    let mut once = Once {
        key,
        by_title: !body.allow_duplicate,
        below: parent_override,
        scope: require_read_scope(actor)?,
    };
    match state.store.made_for_key(company_id, &once).await? {
        Some(MadeOnce::Before(issue, why)) => {
            return made_before(state, actor, (&issue, why), None).await;
        }
        Some(MadeOnce::KeyIsUsed) => return Err(key_is_used()),
        Some(MadeOnce::New(_)) | None => {}
    }
    let ready = ready_with_data(state, actor, company_id, parent_override, body).await?;
    // What was asked can begin alike, and be something else.
    once.by_title &= !ready.creator.needs_title;
    let channel = ready.creator.post.as_ref();
    let channel = channel.and_then(|post| Some((post.channel.clone()?, &post.scope)));
    let is_there = match channel {
        Some((path, scope)) => {
            let at = ChannelRef::Path(path);
            state.store.channel(company_id, &at, scope).await?.is_some()
        }
        None => true,
    };
    let (store, what) = (&state.store, (&ready.new, &ready.creator));
    let made = store.create_once(company_id, ready.id, what, &once).await?;
    let issue = match made {
        MadeOnce::New(issue) => issue,
        MadeOnce::Before(issue, why) => {
            let wanted = Some((&ready, once.key.as_deref()));
            return made_before(state, actor, (&issue, why), wanted).await;
        }
        MadeOnce::KeyIsUsed => return Err(key_is_used()),
    };
    if ready.creator.post.is_some() {
        state.log_bell.ring(company_id);
    }
    tell_of_new(state, actor, &issue, &ready).await;
    sync_issue_title_description(state, &issue).await?;
    if !is_there {
        tell_of_channel(state, actor, &issue).await?;
    }
    issue_response(state, actor, StatusCode::CREATED, &issue).await
}

/// Answer with the task that is there already. With `wanted` it only looks like
/// what was asked for, and counts as that from now on.
async fn made_before(
    state: &AppState,
    actor: &Actor,
    (issue, why): (&Issue, &str),
    wanted: Option<(&ReadyIssue, Option<&str>)>,
) -> HandlerResult {
    let company = issue.company_id;
    if matches!(actor, Actor::Agent { .. }) {
        // It could not have made that one either.
        let given = Given::New {
            project: issue.project_id,
            parent: issue.parent_id,
        };
        let to = (issue.assignee_agent_id, issue.assignee_user_id.as_deref());
        task_giving::may_give(state, actor, company, given, to).await?;
    }
    if let Some((ready, key)) = wanted {
        let (store, by) = (&state.store, &ready.creator);
        let above = issue.parent_id.filter(|_| by.blocks_parent);
        let taken = store.take_as_made((company, issue.id), key, above, by);
        if taken.await?
            && let Some(above) = above
        {
            task_blockers::file_one_more(state, actor, (company, above), issue.id).await;
        }
    }
    let mut told = issue_value(state, actor, issue).await?;
    told["deduplicated"] = json!(true);
    told["deduplicationReason"] = json!(why);
    Ok(json_response(StatusCode::OK, told))
}

fn key_is_used() -> ApiError {
    ApiError::detailed(
        StatusCode::CONFLICT,
        "Idempotency key has already been used for something else",
        "idempotency_conflict",
        json!({}),
    )
}

/// A new task that may be made, with its labels, its data and its channel.
pub(crate) async fn ready_with_data(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    parent: Option<Uuid>,
    mut body: CreateIssueBody,
) -> Result<ReadyIssue, ApiError> {
    let mut data = std::mem::take(&mut body.data);
    let words = body.description.clone();
    let mut ready = ready_issue(state, actor, company, parent, body).await?;
    if let Some(labels) = data.label_ids.take() {
        task_data::check_labels(state, company, &labels).await?;
        ready.creator.tags = labels;
    }
    let post = task_data::of_new(state, actor, company, data, words.as_deref()).await?;
    Ok(match post {
        Some(post) => ready.posted(post),
        None => ready,
    })
}

/// Tell that the channel of a task was just made for it.
async fn tell_of_channel(state: &AppState, actor: &Actor, issue: &Issue) -> Result<(), ApiError> {
    let company = issue.company_id;
    let task = state.store.program_task(company, issue.id).await?;
    if let Some((id, path)) = task.channel {
        let (on, details) = (("channel", id), json!({ "path": path }));
        note_change(state, actor, company, "channel.created", on, &details).await;
    }
    Ok(())
}

/// A new task that may be made.
pub(crate) struct ReadyIssue {
    id: Uuid,
    company: Uuid,
    new: NewIssue,
    creator: IssueCreator,
    blockers: Blockers,
    is_child: bool,
}

/// Whether all of these can also be saved, as some of what can be wrong with a
/// task is only known then.
pub(crate) async fn check_ready_issues(
    state: &AppState,
    company: Uuid,
    all: &[ReadyIssue],
) -> Result<Result<(), (usize, ApiError)>, ApiError> {
    let all: Vec<_> = all
        .iter()
        .map(|ready| (ready.id, &ready.new, &ready.creator))
        .collect();
    let could = state.store.check_new_issues(company, &all).await?;
    Ok(could.map_err(|(at, err)| (at, err.into())))
}

impl ReadyIssue {
    /// The same as a part of an accepted plan.
    pub(crate) fn part_of(mut self, part: paperclip_db::plan_splits::PlanPart) -> Self {
        self.creator.part_of = Some(part);
        self
    }

    /// The same, filed in a channel.
    pub(crate) fn posted(mut self, post: NewPost) -> Self {
        self.creator.post = Some(post);
        self
    }

    /// The same, which waits for these that are made together with it.
    pub(crate) fn after(mut self, tasks: &[Uuid]) -> Result<Self, ApiError> {
        if tasks.is_empty() {
            return Ok(self);
        }
        if self.creator.trust.is_some() {
            return Err(refuse_to_block());
        }
        self.blockers.wait_for(tasks);
        self.new.blocked_by_issue_ids.extend(tasks);
        Ok(self)
    }

    pub(crate) fn id(&self) -> Uuid {
        self.id
    }

    pub(crate) fn agent(&self) -> Option<Uuid> {
        self.new.assignee_agent_id
    }

    /// The task and who makes it, to be saved together with something else.
    pub(crate) fn taken(self) -> (NewIssue, IssueCreator) {
        (self.new, self.creator)
    }
}

/// Whether this task may be made. With `parent_override` it is one below that,
/// and takes over its project and its goal unless others are said.
pub(crate) async fn ready_issue(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    parent_override: Option<Uuid>,
    body: CreateIssueBody,
) -> Result<ReadyIssue, ApiError> {
    let (title, needs_title) =
        new_tasks::title_of(actor, body.title.as_deref(), body.description.as_deref())?;
    let plan = new_tasks::plan_of(body.initial_plan)?;
    let priority = parse_priority(&body.priority)?;
    let status = parse_status(body.status.as_deref())?;
    let private = parse_private(body.visibility.as_deref())? == Some(true);
    let mut project_id = parse_opt_uuid(&body.project_id, "projectId")?;
    let mut goal_id = parse_opt_uuid(&body.goal_id, "goalId")?;
    let parent_id = parent_override.or(parse_opt_uuid(&body.parent_id, "parentId")?);
    let mut description = body.description;
    let mut parent_issue = None;
    // Work may only be placed where its author can look (TS answers a
    // hidden parent or project as a missing one).
    if let Some(parent) = parent_id {
        let not_found = || ApiError::not_found("Parent issue not found");
        match load_issue(state, actor, parent).await {
            Ok(parent) if parent.company_id == company_id => parent_issue = Some(parent),
            Ok(_) | Err(ApiError::NotFound(_)) => return Err(not_found()),
            Err(err) => return Err(err),
        }
    }
    if let Some(project) = project_id {
        let scope =
            read_scope(actor).ok_or_else(|| ApiError::unauthorized("authentication required"))?;
        let readable = state
            .store
            .project_readable(company_id, &scope, project)
            .await
            .map_err(ApiError::from)?;
        if !readable {
            return Err(ApiError::not_found("Project not found"));
        }
    }
    task_watchdogs::may_make(state, actor, company_id, parent_id).await?;
    let above_it = parent_issue.filter(|_| parent_override.is_some());
    let blocks_parent = above_it.is_some() && body.block_parent_until_done;
    if let Some(parent) = &above_it {
        project_id = project_id.or(parent.project_id);
        goal_id = goal_id.or(parent.goal_id);
        let criteria = body.acceptance_criteria.unwrap_or_default();
        description = with_criteria(description, &criteria)?;
        let open = state.store.open_children(company_id, parent.id).await?;
        if open >= MOST_CHILDREN as i64 {
            return Err(validation(format!(
                "A task can have at most {MOST_CHILDREN} open tasks below it"
            )));
        }
        if blocks_parent {
            // That changes the one above as well.
            task_giving::may_change(state, actor, parent).await?;
            require_trust_of(state, actor, parent, refuse_to_block).await?;
        }
    }
    workspace_policy::refuse_later([
        ("executionWorkspaceId", &body.execution_workspace_id),
        ("workspaceSelection", &body.workspace_selection),
        (
            "inheritExecutionWorkspaceFromIssueId",
            &body.inherit_execution_workspace_from_issue_id,
        ),
    ])?;
    let sent = SentWorkspace {
        project_workspace_id: body.project_workspace_id,
        preference: body.execution_workspace_preference,
        settings: body.execution_workspace_settings,
    };
    let mut above = None;
    if let (Some(parent), Some(project)) = (parent_id, project_id)
        && state.store.get_issue(parent).await?.project_id == Some(project)
    {
        above = Some(state.store.task_workspace(parent).await?);
    }
    let above = above.as_ref();
    let workspace =
        workspace_policy::new_task_workspace(state, actor, company_id, project_id, sent, above)
            .await?;
    let assignee_agent_id = parse_opt_uuid(&body.assignee_agent_id, "assigneeAgentId")?;
    let assignee_user_id = body.assignee_user_id.filter(|s| !s.is_empty());
    if assignee_agent_id.is_some() && assignee_user_id.is_some() {
        return Err(validation("issue can only have one assignee"));
    }
    // A new task under a private one is private itself, and shows its assignee
    // only what is written there.
    let to = (assignee_agent_id, assignee_user_id.as_deref());
    let new = Given::New {
        project: project_id,
        parent: parent_id,
    };
    task_giving::may_give(state, actor, company_id, new, to).await?;
    task_giving::may_reach(state, actor, company_id, None).await?;
    let watchdog = match body.watchdog {
        Some(wanted) => {
            let place = (parent_id, project_id);
            Some(task_watchdogs::ready(state, actor, company_id, place, wanted).await?)
        }
        None => None,
    };
    let blockers = match &body.blocked_by_issue_ids {
        Some(names) => task_blockers::wanted(state, actor, company_id, None, names).await?,
        None => Blockers::default(),
    };
    if status == Some(IssueStatus::InProgress) {
        let has_assignee = assignee_agent_id.is_some() || assignee_user_id.is_some();
        task_blockers::may_begin(blockers.is_waiting, has_assignee)?;
    }
    // Z1 issue stamp (Phase 18 contract pin 3a): mint the id
    // first so the trust resolver reads this (not-yet-inserted)
    // issue's context; stamp + row land in one INSERT via
    // `create_issue_stamped`. Agent actors only — board stamps
    // NULL with no resolver call. A denied preset answers 403
    // before any row exists. Client-supplied `sourceTrust` has
    // no body field and is ignored. Known bound (recorded, not
    // fixed): the resolver reads issue policy from the DB, so
    // the absent prealloc row resolves policy None — identical
    // today because `CreateIssueBody` has no `executionPolicy`.
    let stamp_id = Uuid::new_v4();
    let source_trust = match actor {
        Actor::Agent {
            agent_id, run_id, ..
        } => {
            let trust_state = crate::services::trust_preset::resolve_actor_source_trust_state(
                &state.store,
                &crate::services::trust_preset::IssueTrustContext {
                    issue_id: stamp_id,
                    company_id,
                    project_id,
                },
                &crate::services::trust_preset::SourceTrustActor {
                    agent_id: Some(*agent_id),
                    run_id: *run_id,
                },
            )
            .await
            .map_err(|deny| ApiError::forbidden(deny.detail))?;
            trust_state.stamp()
        }
        _ => None,
    };
    if source_trust.is_some() && !blockers.named.is_empty() {
        return Err(refuse_to_block());
    }
    let unblock = match &body.unblock_descriptor {
        Some(said) => {
            let first = (status.unwrap_or(IssueStatus::Backlog), assignee_agent_id);
            Some(task_unblocking::checked(state, actor, company_id, first, said).await?)
        }
        None => None,
    };
    Ok(ReadyIssue {
        id: stamp_id,
        company: company_id,
        new: NewIssue {
            project_id,
            goal_id,
            parent_id,
            title,
            description,
            priority,
            assignee_agent_id,
            assignee_user_id,
            blocked_by_issue_ids: blockers.named.clone(),
        },
        creator: IssueCreator {
            private,
            status,
            workspace,
            wrote: true,
            trust: source_trust,
            blocks_parent,
            watchdog,
            unblock,
            needs_title,
            plan,
            ..crate::services::authorization::issue_creator(actor)
        },
        blockers,
        is_child: parent_override.is_some(),
    })
}

/// Make a task that may be made, and tell of it.
pub(crate) async fn save_issue(
    state: &AppState,
    actor: &Actor,
    ready: ReadyIssue,
) -> Result<Issue, ApiError> {
    save_new_issue(state, actor, ready)
        .await
        .map(|(issue, _)| issue)
}

/// What was filed in a channel, and whether that is new.
pub(crate) fn posted(posted: Posted) -> Result<(Issue, bool), ApiError> {
    match posted {
        Posted::New(issue) => Ok((issue, true)),
        Posted::Before(issue) => Ok((issue, false)),
        Posted::KeyIsUsed => Err(key_is_used()),
    }
}

/// The same, and whether it is new: a post can be there from before.
pub(crate) async fn save_new_issue(
    state: &AppState,
    actor: &Actor,
    ready: ReadyIssue,
) -> Result<(Issue, bool), ApiError> {
    let (company, id) = (ready.company, ready.id);
    let (new, creator) = (&ready.new, &ready.creator);
    let trust = creator.trust.as_ref();
    let store = &state.store;
    let issue = match &creator.post {
        None => {
            let saved = store.create_issue_stamped(company, id, trust, new, creator);
            saved.await?
        }
        Some(_) => {
            let saved = store.create_post(company, id, new, creator);
            match posted(saved.await?)? {
                (issue, true) => {
                    state.log_bell.ring(company);
                    issue
                }
                before => return Ok(before),
            }
        }
    };
    tell_of_new(state, actor, &issue, &ready).await;
    sync_issue_title_description(state, &issue).await?;
    Ok((issue, true))
}

/// Make all of these or none, where each waits only for those before it.
/// `names` is kept for who asks again with the same key.
pub(crate) async fn save_new_issues(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    all: &[ReadyIssue],
    (once, names): (Option<&BatchOnce>, &BatchTasks),
) -> Result<BatchMade, ApiError> {
    let new: Vec<_> = all
        .iter()
        .map(|ready| (ready.id, &ready.new, &ready.creator))
        .collect();
    let made = state.store.create_batch(company, &new, once, names).await?;
    if let BatchMade::New(issues) = &made {
        state.log_bell.ring(company);
        for (issue, ready) in issues.iter().zip(all) {
            tell_of_new(state, actor, issue, ready).await;
        }
        // They are there, and who asked would else make them again.
        let synced = async {
            let known = named_tasks(state, company).await?;
            for issue in issues {
                if let Err(err) = sync_words_of(state, issue, &known).await {
                    tracing::error!(%err, issue = %issue.id, "which tasks it names is not known");
                }
            }
            Ok::<_, ApiError>(())
        };
        if let Err(err) = synced.await {
            tracing::error!(%err, "which tasks new ones name is not known");
        }
    }
    Ok(made)
}

/// Tell of a task that was just made.
async fn tell_of_new(state: &AppState, actor: &Actor, issue: &Issue, ready: &ReadyIssue) {
    let ReadyIssue {
        company: company_id,
        new,
        creator,
        blockers,
        is_child,
        ..
    } = ready;
    let company_id = *company_id;
    let is_in_channel = (creator.post.as_ref()).is_some_and(|post| post.channel.is_some());
    let is_mere_post = is_in_channel && issue.status == IssueStatus::Backlog;
    let action = match is_child {
        true => "issue.child_created",
        false if is_mere_post => "channel.post_created",
        false => "issue.created",
    };
    let mut details = json!({
        "identifier": issue.identifier,
        "status": issue.status,
        "projectId": issue.project_id,
        "parentId": issue.parent_id,
        "assigneeAgentId": issue.assignee_agent_id,
        "assigneeUserId": issue.assignee_user_id,
        "createdByRequest": true,
    });
    if let Some(post) = &creator.post {
        details["channel"] = json!(post.channel);
    }
    let entity = ("issue", issue.id);
    note_change(state, actor, company_id, action, entity, &details).await;
    if !blockers.named.is_empty() {
        task_blockers::file(state, actor, issue, blockers).await;
    }
    if let Some(parent) = new.parent_id.filter(|_| creator.blocks_parent) {
        task_blockers::file_one_more(state, actor, (company_id, parent), issue.id).await;
    }
    if let Some(plan) = &creator.plan {
        let document = plan.document.to_string();
        let of = (company_id, issue.id);
        let key = Some("plan");
        let synced =
            sync_reference_source(state, of.0, of.1, "document", &document, key, &plan.text);
        if let Err(err) = synced.await {
            tracing::error!(%err, issue = %issue.id, "which tasks a plan names is not known");
        }
    }
    task_wakes::created(state, actor, issue).await;
    if creator.watchdog.is_some() {
        task_watchdogs::note_new(state, actor, issue).await;
    }
}

/// What of a task is different, for the feed: from what to what, and only
/// the names of the texts.
pub(crate) fn issue_change(before: &Issue, after: &Issue) -> Value {
    let values = |issue: &Issue| {
        json!({
            "status": issue.status,
            "priority": issue.priority,
            "assigneeAgentId": issue.assignee_agent_id,
            "assigneeUserId": issue.assignee_user_id,
        })
    };
    let (old, new) = (values(before), values(after));
    let mut details = json!({ "identifier": after.identifier });
    let (mut changes, mut previous) = (json!({}), json!({}));
    for key in ["status", "priority", "assigneeAgentId", "assigneeUserId"] {
        if old[key] != new[key] {
            changes[key] = json!({ "from": old[key], "to": new[key] });
            previous[key] = old[key].clone();
            details[key] = new[key].clone();
        }
    }
    let mut texts = Vec::new();
    if before.title != after.title {
        texts.push("title");
    }
    if before.description != after.description {
        texts.push("description");
    }
    details["changes"] = changes;
    details["_previous"] = previous;
    details["changedTexts"] = json!(texts);
    details
}

/// File that somebody took a task or gave it back.
async fn note_status(state: &AppState, actor: &Actor, action: &str, before: &Issue, now: &Issue) {
    let details = json!({
        "identifier": now.identifier,
        "agentId": now.assignee_agent_id,
        "status": now.status,
        "_previous": { "status": before.status },
    });
    let entity = ("issue", now.id);
    note_change(state, actor, now.company_id, action, entity, &details).await;
}

pub(crate) async fn create_issue(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<CreateIssueBody>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    to_the_end(async move { create_issue_inner(&state, &actor, cid, None, body).await }).await
}

async fn get_issue(
    State(state): State<AppState>,
    caller: Caller,
    Path(reference): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    if caller.is_limited() || query.get("view").is_some_and(|view| view == "thread") {
        let told = routes_program_tasks::thread(&state, &caller, &reference).await?;
        return Ok(json_response(StatusCode::OK, told));
    }
    let actor = &caller.actor;
    let issue = load_issue_by_ref(&state, actor, &reference).await?;
    issue_response(&state, actor, StatusCode::OK, &issue).await
}

async fn patch_issue(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    if routes_task_handling::is_for_a_program(&caller, &body) {
        let told = routes_task_handling::change(state, caller, &id, body).await?;
        return Ok(json_response(StatusCode::OK, told));
    }
    let body: PatchIssueBody = parsed(body)?;
    // Else a task could be changed and nobody told of it.
    to_the_end(change_issue(state, caller.actor, id, body)).await
}

/// The same for others that change a task, who say it as people do.
pub(crate) async fn change_task(
    state: &AppState,
    actor: &Actor,
    id: Uuid,
    change: Value,
    expected: impl Into<Expected>,
    program: Option<ProgramChange>,
) -> Result<(), ApiError> {
    let change = serde_json::from_value::<PatchIssueBody>(change);
    let mut change = change.map_err(|err| ApiError::internal(err.to_string()))?;
    change.expected = expected.into();
    change.program = program;
    change.is_from_server = true;
    change_issue(state.clone(), actor.clone(), id.to_string(), change)
        .await
        .map(|_| ())
}

async fn change_issue(
    state: AppState,
    actor: Actor,
    id: String,
    mut body: PatchIssueBody,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let issue = load_issue(&state, &actor, id).await?;
    if let Some(title) = body.title.as_mut().filter(|title| !title.trim().is_empty()) {
        *title = new_tasks::safe_title(&actor, title);
    }
    let comment = body.take_comment()?;
    if body.is_empty()
        && let Some(comment) = comment
    {
        // That is allowed on more tasks than changing them.
        let comment = with_data(&state, &actor, issue.company_id, comment).await?;
        let said = speak(&state, &actor, &issue, comment).await?;
        let now = state.store.get_issue(id).await?;
        let mut value = issue_value(&state, &actor, &now).await?;
        value["comment"] = said;
        return Ok(json_response(StatusCode::OK, value));
    }
    // sourceTrust writer gate (Phase 11 S1.5, D2 board-only):
    // an agent presenting `executionPolicy` (any value incl.
    // null) answers 403 before the assignee gate, unless it is
    // only about the monitor (P41); board values
    // validate the trust subtree (stages stay opaque).
    // Null clears via the widened setter (S1.6.2).
    let mut monitor = None;
    if let Some(policy) = &body.execution_policy {
        if matches!(actor, Actor::Agent { .. }) {
            let saved = state.store.get_issue_execution_policy(id).await?;
            task_monitors::refuse_more(saved.as_ref(), policy.as_ref().unwrap_or(&Value::Null))?;
        }
        monitor = match policy {
            Some(policy) => task_monitors::asked(policy, &actor)?,
            None => Some(task_monitors::Wanted::Clear),
        };
        if let Some(Some(value)) = &body.execution_policy {
            if !value.is_object() {
                return Err(validation(
                    "field executionPolicy must be an object or null",
                ));
            }
            crate::services::trust_preset::validate_trust_policy(value)
                .map_err(|reason| validation(format!("invalid executionPolicy: {reason}")))?;
        }
    }
    // It has a place of its own, and the rest is not for agents to change.
    if let Some(Some(Value::Object(policy))) = &mut body.execution_policy {
        let had_monitor = policy.remove("monitor").is_some();
        if matches!(actor, Actor::Agent { .. }) || (had_monitor && policy.is_empty()) {
            body.execution_policy = None;
        }
    }
    let agent_value = match &body.assignee_agent_id {
        Some(Some(raw)) => Some(
            Uuid::parse_str(raw.trim())
                .map_err(|_| validation("assigneeAgentId must be a valid uuid"))?,
        ),
        _ => None,
    };
    let user_present = body.assignee_agent_id.is_some();
    let user_value: Option<String> = match &body.assignee_user_id {
        Some(Some(raw)) if !raw.is_empty() => Some(raw.clone()),
        _ => None,
    };
    let user_field_present = body.assignee_user_id.is_some();
    if user_present && user_field_present && agent_value.is_some() && user_value.is_some() {
        return Err(validation("issue can only have one assignee"));
    }
    task_giving::may_change(&state, &actor, &issue).await?;
    let data = std::mem::take(&mut body.data);
    let words = body.description.as_ref();
    let data = task_data::of_change(&state, &actor, &issue, data, words).await?;
    body.program = match (body.program.take(), data) {
        // Programs say all else in their own way.
        (Some(program), Some(data)) => Some(ProgramChange {
            blocks: data.blocks,
            ..program
        }),
        (program, data) => program.or(data),
    };
    let private = parse_private(body.visibility.as_deref())?;
    // The agent on a task may close it to others, never open it.
    let is_own = require_assignee_actor(&actor, &issue).is_ok();
    let may_close = is_own && matches!(actor, Actor::Agent { .. });
    if private.is_some() && !(private == Some(true) && may_close) {
        crate::routes_privacy::require_issue_privacy_manager(&state, &actor, &issue).await?;
    }
    if !is_own && body.changes_workspace() {
        return Err(ApiError::forbidden(
            "Only the agent of a task may choose where it is worked on",
        ));
    }
    if let Some(title) = &body.title
        && title.trim().is_empty()
    {
        return Err(validation("title must not be empty"));
    }
    let priority = match &body.priority {
        Some(raw) => Some(
            IssuePriority::from_str(raw.trim())
                .map_err(|_| validation(format!("invalid priority {raw:?}")))?,
        ),
        None => None,
    };
    let status = parse_status(body.status.as_deref())?;
    let blockers = match &body.blocked_by_issue_ids {
        Some(names) => {
            require_trust_of(&state, &actor, &issue, refuse_to_block).await?;
            let wanted = task_blockers::wanted(&state, &actor, issue.company_id, Some(id), names);
            Some(wanted.await?)
        }
        None => None,
    };
    let was_waiting = state.store.waits_for_tasks(issue.company_id, id).await?;
    let is_waiting = blockers.as_ref().map_or(was_waiting, |b| b.is_waiting);
    // Setting one assignee kind clears the other (single-assignee rule),
    // unless the body explicitly sets the other field itself.
    let mut assignee_agent_id = if user_present {
        Some(agent_value)
    } else {
        None
    };
    let mut assignee_user_id = if user_field_present {
        Some(user_value.clone())
    } else {
        None
    };
    if agent_value.is_some() && !user_field_present {
        assignee_user_id = Some(None);
    }
    if user_value.is_some() && !user_present {
        assignee_agent_id = Some(None);
    }
    // Being assigned a private task gives lasting access to it, so a
    // person who hands it over must manage its access (D86).
    let reassigned = assignee_agent_id.is_some_and(|id| id != issue.assignee_agent_id)
        || assignee_user_id
            .as_ref()
            .is_some_and(|id| *id != issue.assignee_user_id);
    let by_person = reassigned && matches!(actor, Actor::Board { .. });
    if by_person && issue.visibility != "open" {
        crate::routes_privacy::require_issue_privacy_manager(&state, &actor, &issue).await?;
    }
    if reassigned {
        let to = (
            assignee_agent_id.flatten(),
            assignee_user_id.as_ref().and_then(Option::as_deref),
        );
        let given = Given::Task(&issue);
        task_giving::may_give(&state, &actor, issue.company_id, given, to).await?;
    }
    workspace_policy::refuse_later([
        ("executionWorkspaceId", &body.execution_workspace_id),
        ("workspaceSelection", &body.workspace_selection),
        (
            "inheritExecutionWorkspaceFromIssueId",
            &body.inherit_execution_workspace_from_issue_id,
        ),
    ])?;
    let sent = SentWorkspace {
        project_workspace_id: body.project_workspace_id.clone(),
        preference: body.execution_workspace_preference.clone(),
        settings: body.execution_workspace_settings.clone(),
    };
    let saved = state.store.task_workspace(id).await?;
    let workspace = task_workspace_change(
        &state,
        &actor,
        issue.company_id,
        issue.project_id,
        sent,
        &saved,
    )
    .await?;
    // Who has it once this is saved, for the checks that come before that.
    let mut aim = issue.clone();
    if let Some(agent) = assignee_agent_id {
        aim.assignee_agent_id = agent;
    }
    if let Some(person) = &assignee_user_id {
        aim.assignee_user_id = person.clone();
    }
    let next = status.unwrap_or(issue.status);
    let unblock = match &body.unblock_descriptor {
        None => None,
        Some(None) => Some(None),
        Some(Some(said)) => {
            let then = (next, aim.assignee_agent_id);
            let checked = task_unblocking::checked(&state, &actor, issue.company_id, then, said);
            Some(Some(checked.await?))
        }
    };
    let is_blocked_now = next == IssueStatus::Blocked && issue.status != IssueStatus::Blocked;
    if is_blocked_now && !body.is_from_server {
        let is_named = matches!(unblock, Some(Some(_)));
        let is_waiting = match &blockers {
            // One that nobody will do holds nothing up.
            Some(new) => {
                let store = &state.store;
                store.is_any_to_do(issue.company_id, &new.named).await?
            }
            None => is_waiting,
        };
        task_unblocking::may_block(&state, &issue, (is_waiting, is_named)).await?;
    }
    if let Some(next) = status.filter(|next| *next != issue.status) {
        if next == IssueStatus::InProgress {
            let has_assignee = aim.assignee_agent_id.is_some() || aim.assignee_user_id.is_some();
            task_blockers::may_begin(is_waiting, has_assignee)?;
        }
        // What takes a task up again by a comment is refused here as well.
        let is_blocked = issue.status == IssueStatus::Blocked;
        let is_reopened = issue.status.is_terminal() && !next.is_terminal();
        if matches!(actor, Actor::Agent { .. }) && (is_blocked || is_reopened) {
            require_trust_of(&state, &actor, &issue, refuse_to_resume).await?;
            may_resume(&state, &issue, is_blocked && is_waiting, false).await?;
        }
    }
    if let Some(wanted) = &monitor {
        let then = (&issue, &aim, status.unwrap_or(issue.status));
        task_monitors::may_change(&state, &actor, then, wanted).await?;
    }
    let said = match comment {
        Some(comment) => {
            let comment = with_data(&state, &actor, issue.company_id, comment).await?;
            let ready = ready_comment(&state, &actor, &issue, comment).await?;
            // An agent is asked about the task it has, not the one it hands on.
            let of = match actor {
                Actor::Agent { .. } => &issue,
                _ => &aim,
            };
            let mut takes_up = false;
            if ready.asks_for_more() || status.is_none() {
                let takes = ready.takes_up(&state, &actor, of, is_waiting);
                takes_up = takes.await? && status.is_none();
            }
            state
                .store
                .check_comment(&ready.of(&issue))
                .await
                .map_err(comment_refused)?;
            Some((ready, takes_up))
        }
        None => None,
    };
    let ends = status == Some(IssueStatus::Done) && issue.status != IssueStatus::Done;
    if ends && matches!(actor, Actor::Agent { .. }) {
        let changed = body.program.as_ref();
        let asked = match changed.and_then(|change| change.demand.as_ref()) {
            Some(demand) => demand.schema.clone(),
            None => {
                let task = state.store.program_task(issue.company_id, id).await?;
                task.result_schema
            }
        };
        if let Some(asked) = &asked {
            let mut given = Vec::new();
            if let Some(blocks) = changed.and_then(|change| change.blocks.as_ref()) {
                given.extend_from_slice(blocks.brought());
            }
            if let Some(words) = said.as_ref().and_then(|(ready, _)| ready.program.as_ref()) {
                given.extend_from_slice(&words.blocks);
            }
            task_data::require_result(&state, &actor, &issue, asked, &given).await?;
        }
        // Nobody asks for something else until it is saved.
        body.expected.demand = Some(asked);
    } else if status == Some(IssueStatus::Done) && matches!(actor, Actor::Agent { .. }) {
        // It was done already. Whoever takes it up again meanwhile is heard.
        body.expected.status.get_or_insert(IssueStatus::Done);
    }
    let changes_labels = (body.program.as_ref()).is_some_and(|change| change.tags.is_some());
    let had_labels = match changes_labels {
        true => label_ids_of(&state, id).await?,
        false => BTreeSet::new(),
    };
    let has_other_fields = body.title.is_some()
        || body.description.is_some()
        || priority.is_some()
        || assignee_agent_id.is_some()
        || assignee_user_id.is_some()
        || private.is_some()
        || body.program.is_some();
    if has_other_fields {
        let by = written_by(&state, &actor, &issue).await;
        state
            .store
            .update_issue(
                id,
                IssueUpdate {
                    title: body.title.clone(),
                    description: body.description.clone(),
                    priority,
                    assignee_agent_id,
                    assignee_user_id,
                    private,
                    assign_only_open: reassigned && private.is_none() && issue.visibility == "open",
                    expected: body.expected.clone(),
                    program: body.program.clone(),
                    by,
                },
            )
            .await
            .map_err(ApiError::from)?;
    }
    let rest = async {
        // Not before what can still be refused, but before anybody is woken.
        if let Some((ready, _)) = &said
            && ready.interrupt
        {
            interrupt(&state, &actor, &issue).await?;
        }
        if let Some(agent) = issue.assignee_agent_id
            && (aim.assignee_agent_id, &aim.assignee_user_id)
                != (issue.assignee_agent_id, &issue.assignee_user_id)
        {
            // But not the run that hands it on itself.
            let except = match &actor {
                Actor::Agent { run_id, .. } => *run_id,
                _ => None,
            };
            let why = TaskStop::Reassigned;
            stop_run(&state, &actor, &issue, Some(agent), except, why).await?;
        }
        if let Some(blockers) = &blockers {
            task_blockers::save(&state, &actor, &issue, blockers).await?;
        }
        let expected = &body.expected;
        let blocks_too = status == Some(IssueStatus::Blocked) && unblock.is_some();
        if let Some(unblock) = &unblock {
            // Together, as else it could be blocked and nobody know by what.
            let by = written_by(&state, &actor, &issue).await;
            let expected = blocks_too.then_some(expected);
            let (on, store) = ((issue.company_id, id), &state.store);
            store
                .set_unblock(on, expected, unblock.as_ref(), &by)
                .await?;
        }
        if status == Some(IssueStatus::Cancelled) {
            // The outgoing assignee can still be running after releasing checkout.
            if let Some(run_id) = state
                .store
                .cancel_issue_from_patch(issue.company_id, id, issue.assignee_agent_id, expected)
                .await?
            {
                heartbeat::signal_cancel(&run_id);
            }
        } else if let Some(new_status) = status.filter(|_| !blocks_too) {
            let stamp = if new_status.is_terminal() {
                Some(now())
            } else {
                None
            };
            let store = &state.store;
            store
                .set_expected_status(id, new_status, stamp, expected)
                .await?;
        }
        if workspace != TaskWorkspaceChange::default() {
            let store = &state.store;
            store
                .change_task_workspace(issue.company_id, id, &saved, &workspace)
                .await?;
        }
        if body.execution_policy.is_some() {
            let clear = Value::Null;
            let policy: &Value = match &body.execution_policy {
                Some(Some(value)) => value,
                _ => &clear,
            };
            state
                .store
                .set_issue_execution_policy(issue.company_id, id, policy)
                .await
                .map_err(ApiError::from)?;
        }
        if let Some(wanted) = &monitor {
            task_monitors::change(&state, &actor, &issue, wanted).await?;
        }
        Ok::<(), ApiError>(())
    }
    .await;
    // What was saved is filed also when a later part of it fails.
    if let Err(err) = rest {
        if let Ok(updated) = state.store.get_issue(id).await
            && updated != issue
        {
            let (entity, company_id) = (("issue", id), issue.company_id);
            if updated.visibility != issue.visibility {
                let details = json!({ "from": issue.visibility, "to": updated.visibility });
                let action = "issue.visibility_changed";
                note_change(&state, &actor, company_id, action, entity, &details).await;
            }
            let mut details = issue_change(&issue, &updated);
            if state
                .store
                .task_workspace(id)
                .await
                .is_ok_and(|now| now != saved)
            {
                details["changedWorkspace"] = json!(workspace.changed(&saved));
            }
            note_change(
                &state,
                &actor,
                company_id,
                "issue.updated",
                entity,
                &details,
            )
            .await;
            task_monitors::settle(&state, &updated).await;
            task_wakes::changed(&state, &actor, &issue, &updated).await;
        }
        return Err(err);
    }
    let updated = state.store.get_issue(id).await.map_err(ApiError::from)?;
    if updated.visibility != issue.visibility {
        let details = json!({ "from": issue.visibility, "to": updated.visibility });
        let entity = ("issue", id);
        let action = "issue.visibility_changed";
        crate::routes_privacy::log_change(
            &state,
            &actor,
            issue.company_id,
            action,
            entity,
            &details,
        )
        .await?;
    }
    let mut details = issue_change(&issue, &updated);
    let changed = workspace.changed(&saved);
    if !changed.is_empty() {
        details["changedWorkspace"] = json!(changed);
    }
    if let Some(program) = &body.program {
        details["changedFields"] = json!(program.fields());
    }
    if let Some(unblock) = &unblock {
        details["unblockDescriptor"] = json!(unblock);
    }
    if changes_labels {
        let labels = label_ids_of(&state, id).await?;
        if labels != had_labels {
            details["changes"]["labelIds"] = json!({ "from": had_labels, "to": labels });
        }
    }
    let entity = ("issue", id);
    let company_id = issue.company_id;
    note_change(
        &state,
        &actor,
        company_id,
        "issue.updated",
        entity,
        &details,
    )
    .await;
    // RS1: re-sync title + description references after update.
    let synced = sync_issue_title_description(&state, &updated).await;
    task_monitors::settle(&state, &updated).await;
    task_wakes::changed(&state, &actor, &issue, &updated).await;
    if is_blocked_now && let Some(Some(unblock)) = &unblock {
        task_wakes::asked_to_unblock(&state, &actor, &updated, unblock).await;
    }
    if was_waiting && !is_waiting && status != Some(IssueStatus::Blocked) {
        task_wakes::let_go(&state, &actor, &updated).await;
    }
    let said = match said {
        Some((ready, takes_up)) => {
            Some(file_comment(&state, &actor, &updated, ready, takes_up).await?)
        }
        None => None,
    };
    // Said by now, whatever became of the references.
    synced?;
    let updated = match &said {
        Some(_) => state.store.get_issue(id).await?,
        None => updated,
    };
    let mut value = issue_value(&state, &actor, &updated).await?;
    if body.execution_policy.is_some() {
        let policy = state.store.get_issue_execution_policy(id).await?;
        value["executionPolicy"] = policy.unwrap_or(Value::Null);
        let monitor = state.store.task_monitor(id).await?;
        task_monitors::show_on(&mut value, monitor.as_ref());
    }
    if let Some(said) = said {
        value["comment"] = said;
    }
    Ok(json_response(StatusCode::OK, value))
}

async fn check_monitor(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    // Else its agent could look and nobody know that it does.
    to_the_end(async move {
        let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
        actor.require_company(issue.company_id)?;
        task_monitors::check_now(&state, &actor, &issue).await?;
        Ok(json_response(StatusCode::OK, json!({ "ok": true })))
    })
    .await
}

/// Stop the run that is at work on a task, so that what is said now is heard at
/// once.
async fn interrupt(state: &AppState, actor: &Actor, issue: &Issue) -> Result<(), ApiError> {
    let (agent, why) = (issue.assignee_agent_id, TaskStop::Interrupted);
    stop_run(state, actor, issue, agent, None, why).await
}

/// Stop what an agent does on a task, and file that.
async fn stop_run(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    agent: Option<Uuid>,
    except: Option<Uuid>,
    why: TaskStop,
) -> Result<(), ApiError> {
    let (store, company) = (&state.store, issue.company_id);
    let stopped = store.stop_run_of_task(company, issue.id, agent, except, why);
    let Some(run) = stopped.await? else {
        return Ok(());
    };
    let source = match why {
        TaskStop::Interrupted => "issue_comment_interrupt",
        TaskStop::Waiting => "queued_comment_interrupt",
        TaskStop::Reassigned => "issue_reassigned",
        TaskStop::Cancelled => "issue_cancelled",
    };
    end_stopped(state, actor, issue, run, source).await
}

/// Have the program of a stopped run end, and file by whom that was.
pub(crate) async fn end_stopped(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    run: Uuid,
    source: &str,
) -> Result<(), ApiError> {
    let (store, company) = (&state.store, issue.company_id);
    heartbeat::signal_cancel(&run);
    // Not always that of whoever has the task now.
    let agent = store.get_run(run).await?.agent_id;
    let details = json!({ "agentId": agent, "issueId": issue.id, "source": source });
    let (entity, action) = (("heartbeat_run", run), "heartbeat.cancelled");
    note_change(state, actor, company, action, entity, &details).await;
    Ok(())
}

/// Who writes the title or text of a task, and how far to trust that. Of whom
/// nothing can be said, the words show no drafts.
async fn written_by(state: &AppState, actor: &Actor, issue: &Issue) -> IssueCreator {
    let context = IssueTrustContext {
        issue_id: issue.id,
        company_id: issue.company_id,
        project_id: issue.project_id,
    };
    let trust = resolve_document_write_source_trust(&state.store, &context, actor).await;
    let trust = trust.ok().map(|write| write.source_trust);
    IssueCreator {
        wrote: trust.is_some(),
        trust: trust.flatten(),
        ..crate::services::authorization::issue_creator(actor)
    }
}

pub(crate) async fn put_issue_title(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<TitleBody>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let issue = load_issue(&state, &actor, id).await?;
    task_giving::may_change(&state, &actor, &issue).await?;
    let asked = body.title.as_deref().unwrap_or_default().trim();
    if !(1..=LONGEST_TITLE).contains(&asked.chars().count()) {
        return Err(validation(format!(
            "title must have 1 to {LONGEST_TITLE} characters"
        )));
    }
    let run = match &actor {
        Actor::Agent {
            agent_id, run_id, ..
        } => Some((*agent_id, run_id.ok_or_else(not_their_title)?)),
        _ => None,
    };
    let key = new_tasks::key_of(body.idempotency_key.as_deref(), LONGEST_TITLE)?;
    if key.is_some() && run.is_none() {
        return Err(ApiError::bad_request(
            "Title retry keys require an authenticated agent run",
        ));
    }
    let new = NewTitle {
        title: new_tasks::safe_title(&actor, asked),
        only_if_provisional: body.only_if_provisional,
        once: key.map(|key| (key, sha256_hex(asked))),
    };
    let by = written_by(&state, &actor, &issue).await;
    let company = issue.company_id;
    to_the_end(async move {
        let given = state.store.give_title((company, id), run, &new, &by);
        let titled = match given.await? {
            Titling::Done(titled) => titled,
            Titling::NotTheirs => return Err(not_their_title()),
            Titling::KeyIsUsed => return Err(key_is_used()),
            Titling::TooManyKeys => {
                return Err(ApiError::conflict(
                    "Task title retry-key limit reached for this run",
                ));
            }
        };
        if titled.changed {
            // Not again when it is only told once more.
            let updated = state.store.get_issue(id).await?;
            let details = issue_change(&issue, &updated);
            let entity = ("issue", id);
            note_change(&state, &actor, company, "issue.updated", entity, &details).await;
            let (record, title) = (id.to_string(), &updated.title);
            sync_issue_references(&state, company, id, "title", &record, title).await?;
        }
        let told = json!({
            "id": id,
            "title": titled.title,
            "titleNeedsGeneration": titled.needs_title,
            "changed": titled.changed,
        });
        Ok(json_response(StatusCode::OK, told))
    })
    .await
}

fn not_their_title() -> ApiError {
    ApiError::forbidden("Setting a task title requires its assigned agent's active run")
}

async fn delete_issue(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    // Load first: missing/cross-tenant answers 404 (load_issue also
    // answers 401 for Actor::None), so a same-company agent probing an
    // id gets the honest board-gate 403 only for issues that exist in
    // its company — never an existence oracle across tenants.
    let issue = load_issue(&state, &actor, id).await?;
    actor.require_board()?;
    let at = state.clone();
    to_the_end(async move {
        let files = at.store.delete_issue(id).await?;
        forget_files(&at, &files).await;
        Ok(())
    })
    .await?;
    let details = json!({ "parentId": issue.parent_id, "projectId": issue.project_id });
    let entity = ("issue", issue.id);
    let company_id = issue.company_id;
    note_change(
        &state,
        &actor,
        company_id,
        "issue.deleted",
        entity,
        &details,
    )
    .await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub(crate) async fn create_child_issue(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<CreateIssueBody>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let parent = load_issue(&state, &actor, id).await?;
    to_the_end(async move {
        create_issue_inner(&state, &actor, parent.company_id, Some(id), body).await
    })
    .await
}

// -- checkout / release ------------------------------------------------------

async fn checkout_issue(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<CheckoutBody>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let issue = load_issue(&state, &actor, id).await?;
    let body_agent = parse_opt_uuid(&body.agent_id, "agentId")?;
    let agent_id = match &actor {
        Actor::Agent {
            agent_id: self_id, ..
        } => {
            if let Some(target) = body_agent
                && target != *self_id
            {
                return Err(ApiError::forbidden(
                    "agents may only check out issues for themselves",
                ));
            }
            Some(*self_id).or(body_agent)
        }
        Actor::Board { .. } => body_agent.or(issue.assignee_agent_id),
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    };
    let Some(agent_id) = agent_id.or(issue.assignee_agent_id) else {
        return Err(validation("agentId is required to check out an issue"));
    };
    // The run that asks is meant when it is there for this task.
    let own_run = match &actor {
        Actor::Agent {
            run_id: Some(run), ..
        } if body.run_id.is_none() => match state.store.get_run(*run).await {
            Ok(run) => {
                let is_here = run.issue_id == Some(id) && run.agent_id == agent_id;
                (is_here && run.status == HeartbeatRunStatus::Running).then_some(run.id)
            }
            Err(StoreError::NotFound(_)) => None,
            Err(err) => return Err(err.into()),
        },
        _ => None,
    };
    if own_run.is_some() && issue.checkout_run_id == own_run && issue.execution_run_id == own_run {
        return issue_response(&state, &actor, StatusCode::OK, &issue).await;
    }
    let goes_on = issue.status == IssueStatus::InProgress && !issue.is_locked();
    if let Some(expected) = &body.expected_statuses
        && !expected.contains(&issue.status)
        && !goes_on
    {
        return Err(ApiError::conflict(format!(
            "Issue checkout conflict: the task is {} now",
            issue.status.as_str()
        )));
    }
    let own_run = own_run.map(|run| run.to_string());
    let asked_run = body.run_id.or(own_run);
    // F: without an explicit runId, enqueue + checkout atomically in
    // the store (409 via ApiError::from on Conflict).
    if asked_run.is_none() {
        let (actor_type, actor_id) = match &actor {
            Actor::Agent { agent_id: aid, .. } => ("agent".to_owned(), aid.to_string()),
            Actor::Board { .. } => ("board".to_owned(), board_user_id(&actor)),
            Actor::None => ("board".to_owned(), board_user_id(&actor)),
        };
        let checkout = state
            .store
            .enqueue_and_checkout(
                issue.company_id,
                agent_id,
                id,
                "checkout",
                None,
                &json!({}),
                None,
                Some(&actor_type),
                Some(&actor_id),
            )
            .await;
        let (run, checked_out) =
            ApiError::with_tree_access(&state, &actor, issue.company_id, checkout).await?;
        // sourceTrust retain (Phase 11 S1.2): run_once retains
        // again at claim; retain here too so a denied checkout
        // never stands. Explicit-runId arm does not re-retain.
        match crate::services::trust_preset::resolve_and_retain_run_trust_preset(
            &state.store,
            issue.company_id,
            agent_id,
            run.id,
        )
        .await
        {
            Ok(_) => {}
            Err(
                err @ (crate::services::trust_preset::RetainError::Denied { .. }
                | crate::services::trust_preset::RetainError::Conflict(_)),
            ) => {
                let message = err.to_string();
                let _ = state
                    .store
                    .settle_run(
                        run.id,
                        HeartbeatRunStatus::Failed,
                        None,
                        None,
                        Some(&message),
                        None,
                        None,
                        None,
                        None,
                        None,
                    )
                    .await;
                return Err(ApiError::forbidden(message));
            }
            Err(crate::services::trust_preset::RetainError::Store(err)) => {
                return Err(ApiError::from(err));
            }
        }
        note_status(&state, &actor, "issue.checked_out", &issue, &checked_out).await;
        return issue_response(&state, &actor, StatusCode::CREATED, &checked_out).await;
    }
    let run_id = match &asked_run {
        Some(raw) if !raw.trim().is_empty() => {
            Uuid::parse_str(raw.trim()).map_err(|_| validation("runId must be a valid uuid"))?
        }
        Some(_) => return Err(validation("runId must be a valid uuid")),
        None => unreachable!("handled above"),
    };
    let checkout = state.store.checkout_issue(id, agent_id, run_id).await;
    let checked_out =
        ApiError::with_tree_access(&state, &actor, issue.company_id, checkout).await?;
    note_status(&state, &actor, "issue.checked_out", &issue, &checked_out).await;
    issue_response(&state, &actor, StatusCode::CREATED, &checked_out).await
}

async fn release_issue(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<ReleaseBody>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let issue = load_issue(&state, &actor, id).await?;
    if let Actor::Agent { agent_id, .. } = &actor
        && issue.assignee_agent_id != Some(*agent_id)
    {
        return Err(ApiError::forbidden(
            "only the assignee agent may release this issue",
        ));
    }
    let Some(raw_run) = body.run_id.as_deref().filter(|s| !s.trim().is_empty()) else {
        return Err(validation("runId is required"));
    };
    let run_id =
        Uuid::parse_str(raw_run.trim()).map_err(|_| validation("runId must be a valid uuid"))?;
    state
        .store
        .release_issue(id, run_id)
        .await
        .map_err(ApiError::from)?;
    let updated = state.store.get_issue(id).await.map_err(ApiError::from)?;
    note_status(&state, &actor, "issue.released", &issue, &updated).await;
    issue_response(&state, &actor, StatusCode::OK, &updated).await
}

// -- comments ----------------------------------------------------------------

/// Reader-relative comment exposure (Phase 11 S1.4): denied
/// readers answer 403; standard readers redact quarantined
/// bodies (`sourceTrust` projection per S1.6.5 / migration 0029).
pub(crate) async fn comment_exposure(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
) -> Result<crate::services::trust_preset::Exposure, ApiError> {
    let ctx = crate::services::trust_preset::IssueTrustContext {
        issue_id: issue.id,
        company_id: issue.company_id,
        project_id: issue.project_id,
    };
    crate::services::trust_preset::reader_exposure(&state.store, actor, &ctx)
        .await
        .map_err(|deny| ApiError::forbidden(deny.detail))
}

/// Whether what an agent without trust said on a task is shown to somebody as
/// it is. If that is not known it is not.
pub(crate) async fn shows_quarantined(state: &AppState, actor: &Actor, task: Uuid) -> bool {
    use crate::services::trust_preset::Exposure;
    if matches!(actor, Actor::Board { .. }) {
        return true;
    }
    let Ok(issue) = state.store.get_issue(task).await else {
        return false;
    };
    let exposure = comment_exposure(state, actor, &issue).await;
    exposure.is_ok_and(|exposure| exposure == Exposure::Raw)
}

fn redact_comment_values(
    comments: Vec<Value>,
    exposure: crate::services::trust_preset::Exposure,
) -> Vec<Value> {
    if exposure == crate::services::trust_preset::Exposure::Redact {
        comments
            .iter()
            .map(crate::services::trust_preset::sanitize_quarantined_comment)
            .collect()
    } else {
        comments
    }
}

/// D1 person filter for read-compare sites: blank,
/// `"local-board"`, `"unknown"` and `"everybody"` are not a person.
pub(crate) fn d1_person(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let nobody = ["", "local-board", "unknown", crate::auth::EVERYBODY];
    (!nobody.contains(&trimmed)).then(|| trimmed.to_owned())
}

/// Fresh-loaded decide inputs for one actor against one
/// issue (shared by the D10 read rule and the D11/D12 write
/// gates so each request loads authorization inputs once).
struct IssueReadInputs {
    inputs: paperclip_db::AuthorizationInputs,
    decide_actor: crate::services::authorization::DecideActor,
}

async fn load_issue_read_inputs(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
) -> Result<Option<IssueReadInputs>, ApiError> {
    let company_id = issue.company_id;
    let (principal_type, principal_id, responsible) = match actor {
        Actor::Board { user_id, .. } => {
            let id = if user_id.is_nil() {
                "local-board".to_owned()
            } else {
                user_id.to_string()
            };
            ("user", id, None)
        }
        Actor::Agent {
            agent_id,
            responsible_user_id,
            ..
        } => (
            "agent",
            agent_id.to_string(),
            crate::services::authorization::agent_person(responsible_user_id),
        ),
        Actor::None => return Ok(None),
    };
    let inputs = state
        .store
        .load_authorization_inputs(
            company_id,
            principal_type,
            &principal_id,
            responsible.as_deref(),
            issue.project_id,
        )
        .await
        .map_err(ApiError::from)?;
    Ok(Some(IssueReadInputs {
        inputs,
        decide_actor: crate::services::authorization::http_actor(actor),
    }))
}

/// The D10 read decision over pre-loaded inputs: `issue:read`
/// decide (board active membership / agent same-company, both
/// with the responsible-user intersection at use time), then
/// the one task privacy rule and the personal-conversation
/// owner clause. Whoever may read a task may read its
/// comments, project member or not.
async fn issue_read_decision(
    state: &AppState,
    loaded: &IssueReadInputs,
    actor: &Actor,
    issue: &Issue,
) -> Result<bool, ApiError> {
    use crate::services::authorization::{DecideAction, DecideResource, decide};
    let company_id = issue.company_id;
    let read = decide(
        &loaded.decide_actor,
        DecideAction::IssueRead,
        &DecideResource::Company { company_id },
        &loaded.inputs,
    );
    if !read.allowed {
        return Ok(false);
    }
    issue_readable(&state.store, actor, issue).await
}

/// The one `issue:read` rule (run-identity step 1, D10) for
/// comment reads. Callers map `false` to their concealed
/// 404; the trust exposure deny keeps its own shape.
pub(crate) async fn issue_read_allowed(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
) -> Result<bool, ApiError> {
    let Some(loaded) = load_issue_read_inputs(state, actor, issue).await? else {
        return Ok(false);
    };
    issue_read_decision(state, &loaded, actor, issue).await
}

/// Verdict of the D11/D12 write gate over the D10 read rule:
/// read denies conceal as 404 at the route, write denies
/// answer 403 with the decision explanation.
pub(crate) enum IssueWriteGate {
    Allowed,
    ReadDenied,
    WriteDenied(String),
}

/// One-load write gate (run-identity step 1, D11/D12): the
/// D10 read rule first, then the `issue:comment` /
/// `issue:mutate` decide over the same loaded inputs.
pub(crate) async fn issue_write_gate(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    action: crate::services::authorization::DecideAction,
) -> Result<IssueWriteGate, ApiError> {
    use crate::services::authorization::{DecideResource, decide};
    let Some(loaded) = load_issue_read_inputs(state, actor, issue).await? else {
        return Ok(IssueWriteGate::ReadDenied);
    };
    if !issue_read_decision(state, &loaded, actor, issue).await? {
        return Ok(IssueWriteGate::ReadDenied);
    }
    task_watchdogs::may_speak(state, actor, issue).await?;
    let decision = decide(
        &loaded.decide_actor,
        action,
        &DecideResource::Company {
            company_id: issue.company_id,
        },
        &loaded.inputs,
    );
    if decision.allowed {
        Ok(IssueWriteGate::Allowed)
    } else {
        Ok(IssueWriteGate::WriteDenied(decision.explanation))
    }
}

async fn list_comments(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let issue = load_issue(&state, &actor, id).await?;
    if !issue_read_allowed(&state, &actor, &issue).await? {
        return Err(ApiError::not_found("issue not found"));
    }
    let exposure = comment_exposure(&state, &actor, &issue).await?;
    let comments = state
        .store
        .list_comments(issue.id)
        .await
        .map_err(ApiError::from)?;
    Ok(json_response(
        StatusCode::OK,
        Value::Array(redact_comment_values(comments, exposure)),
    ))
}

/// Whether something that is said on a task puts it back to work. What a
/// person says to an agent whose task is closed or blocked does, as long as it
/// does not wait for another task; otherwise it has to be asked for.
async fn takes_up_again(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    (reopen, resume): (bool, bool),
    is_trusted: bool,
    is_waiting: bool,
) -> Result<bool, ApiError> {
    let is_blocked = issue.status == IssueStatus::Blocked;
    let rests = is_blocked || issue.status.is_terminal();
    let is_chat = issue.conversation_agent_id.is_some();
    let waits = is_blocked && is_waiting;
    let is_asked = (reopen || resume) && !is_chat;
    let Actor::Agent { agent_id, .. } = actor else {
        if resume && !is_chat {
            may_resume(state, issue, waits, true).await?;
        }
        if !rests || waits || is_asked {
            return Ok(rests && !waits);
        }
        // Else it would be open with nobody at it.
        let Some(agent) = issue.assignee_agent_id.filter(|_| !is_chat) else {
            return Ok(false);
        };
        return Ok(task_wakes::may_speak_for(state, actor, issue, agent).await);
    };
    if !is_asked {
        return Ok(false);
    }
    if !is_trusted {
        return Err(refuse_to_resume());
    }
    may_resume(state, issue, waits, resume).await?;
    if issue.assignee_agent_id.is_none() {
        return Err(ApiError::conflict(
            "Issue follow-up requires an assigned agent",
        ));
    }
    if issue.assignee_agent_id != Some(*agent_id) {
        return Err(ApiError::forbidden(
            "Agent cannot request follow-up for another agent's issue",
        ));
    }
    // What it still has to say on its closed task does not open that again.
    Ok(rests && (resume || is_blocked))
}

/// Refuse to go on with a task that cannot be gone on with.
async fn may_resume(
    state: &AppState,
    issue: &Issue,
    waits: bool,
    resume: bool,
) -> Result<(), ApiError> {
    if issue.status == IssueStatus::Cancelled && !resume {
        return Err(ApiError::conflict(
            "Cancelled issues must be restored through the dedicated restore flow",
        ));
    }
    if matches!(issue.status, IssueStatus::Backlog | IssueStatus::InReview) {
        return Err(ApiError::conflict(
            "Issue is not resumable through comment follow-up intent",
        ));
    }
    let store = &state.store;
    let pause = store.active_issue_tree_pause(issue.company_id, issue.id);
    if pause.await?.is_some() {
        return Err(ApiError::conflict(
            "Issue follow-up blocked by active subtree pause hold",
        ));
    }
    if waits {
        return Err(ApiError::conflict(
            "Issue follow-up blocked by unresolved blockers",
        ));
    }
    Ok(())
}

/// Put a task back to work for something that was said on it, which is kept
/// also when that fails. Returns what the task was until then.
async fn take_up_again(state: &AppState, actor: &Actor, issue: &Issue) -> Option<IssueStatus> {
    let (store, company, from) = (&state.store, issue.company_id, issue.status);
    let taken = async {
        if !store.take_up_again(company, issue.id, from).await? {
            return Ok(None);
        }
        store.get_issue(issue.id).await.map(Some)
    };
    let now = match taken.await {
        Ok(now) => now?,
        Err(err) => {
            tracing::error!(%err, issue = %issue.id, "a task was not reopened for a comment");
            return None;
        }
    };
    let mut details = issue_change(issue, &now);
    details["source"] = json!("comment");
    details["reopened"] = json!(true);
    details["reopenedFrom"] = json!(from);
    let entity = ("issue", issue.id);
    note_change(state, actor, company, "issue.updated", entity, &details).await;
    Some(from)
}

async fn create_comment(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    Json(body): Json<CommentBody>,
) -> HandlerResult {
    to_the_end(say(state, caller, id, body)).await
}

async fn say(state: AppState, caller: Caller, id: String, mut body: CommentBody) -> HandlerResult {
    // The board has these labels too.
    let labels = body.more.kv_labels.take();
    if body.more.is_there() || caller.is_program() {
        body.more.kv_labels = labels;
        return answer(state, caller, id, body).await;
    }
    body.labels = labels;
    let actor = caller.actor;
    let id = path_uuid(&id)?;
    let issue = load_issue(&state, &actor, id).await?;
    let body = with_data(&state, &actor, issue.company_id, body).await?;
    let said = speak(&state, &actor, &issue, body).await?;
    Ok(json_response(StatusCode::CREATED, said))
}

/// A comment of the board with the data that is in it.
async fn with_data(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    mut body: CommentBody,
) -> Result<CommentBody, ApiError> {
    let said = (body.labels.take(), body.schema_blocks.take());
    let text = body.body.as_deref().unwrap_or_default();
    body.program = task_data::of_comment(state, actor, company, said, text).await?;
    Ok(body)
}

/// A program answers on a task, and is told so in its own way.
async fn answer(
    state: AppState,
    caller: Caller,
    id: String,
    mut body: CommentBody,
) -> HandlerResult {
    let actor = &caller.actor;
    let (issue, program) = program_task(&state, &caller, &id, "post").await?;
    let changes = body.reopen || body.resume || body.interrupt || body.attachment_ids.is_some();
    if changes && !program.may("write") {
        return Err(scope_denied("Scoped credentials can only say something"));
    }
    let more = std::mem::take(&mut body.more);
    let blocks = more.blocks.or(body.schema_blocks.take());
    let blocks = said_blocks(blocks, more.schema)?;
    let blocks = checked_blocks(&state, issue.company_id, &blocks).await?;
    let mut labels = more.labels.unwrap_or_default();
    labels.extend(more.kv_labels.unwrap_or_default());
    program_labels::checked(&labels)?;
    let after = more.after_comment_id.or(more.after);
    let after = match after.as_deref().map(str::trim) {
        None => None,
        Some("none") => Some(None),
        Some(id) => Some(Some(Uuid::parse_str(id).map_err(|_| {
            ApiError::bad_request("after must be the id of a comment, or none")
        })?)),
    };
    let filled = |text: Option<String>| text.filter(|text| !text.trim().is_empty());
    let text = filled(body.body).or(filled(more.text));
    body.body = text.or_else(|| in_words(&blocks));
    let key = filled(more.idempotency_key).or(filled(body.client_request_id));
    let user = matches!(actor, Actor::Board { .. }).then(|| board_user_id(actor));
    let who = (program.agent.as_ref().map(|agent| agent.0), user.as_deref());
    let before = async || match &key {
        Some(key) => state.store.said_before(issue.id, who, key).await,
        None => Ok(None),
    };
    if let Some(before) = before().await? {
        let said = answer_view(&state, actor, &issue, before).await?;
        return Ok(json_response(StatusCode::OK, said));
    }
    body.client_request_id = key.clone();
    body.only_says |= !program.may("write");
    body.program = Some(ProgramComment {
        actor: event_actor(&caller, &program),
        labels,
        is_internal: more.internal.unwrap_or_default(),
        blocks,
        after,
    });
    let (status, said) = match speak(&state, actor, &issue, body).await {
        Ok(said) => {
            let said = path_uuid(said["id"].as_str().unwrap_or_default())?;
            (StatusCode::CREATED, said)
        }
        // The same can have been under way, and be what came since.
        Err(err) if err.status() == StatusCode::CONFLICT => {
            (StatusCode::OK, before().await?.ok_or(err)?)
        }
        Err(err) => return Err(err),
    };
    let said = answer_view(&state, actor, &issue, said).await?;
    Ok(json_response(status, said))
}

/// Say what somebody asked for before, as if they came now. `key` is told only
/// once. It does not take the task up again, and with `is_quiet` wakes nobody.
pub(crate) async fn say_later(
    state: &AppState,
    caller: Caller,
    task: Uuid,
    (text, labels, blocks): (String, BTreeMap<String, String>, Vec<Value>),
    key: String,
    is_quiet: bool,
) -> Result<(), ApiError> {
    let body = CommentBody {
        more: ProgramWords {
            labels: Some(labels),
            blocks: Some(blocks),
            idempotency_key: Some(key),
            ..ProgramWords::default()
        },
        only_says: true,
        is_quiet,
        is_later: true,
        ..CommentBody::saying(text)
    };
    to_the_end(answer(state.clone(), caller, task.to_string(), body))
        .await
        .map(|_| ())
}

/// A task by its id or its name that a program may read and do this to.
pub(crate) async fn program_task(
    state: &AppState,
    caller: &Caller,
    named: &str,
    action: &str,
) -> Result<(Issue, Program), ApiError> {
    let issue = load_issue_by_ref(state, &caller.actor, named.trim()).await?;
    let company = issue.company_id;
    let program = caller.known(state, company, None).await?;
    let task = state.store.program_task(company, issue.id).await?;
    let channel = task.channel.as_ref().map(|(_, path)| path.as_str());
    if !program.reaches(channel) {
        // Where it is instead is not for this key.
        return Err(scope_denied("Caller scopes do not allow this task"));
    }
    program.require(action)?;
    Ok((issue, program))
}

/// Say something on a task and change nothing else.
async fn speak(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    body: CommentBody,
) -> Result<Value, ApiError> {
    let only_says = body.only_says;
    let ready = ready_comment(state, actor, issue, body).await?;
    let store = &state.store;
    let is_waiting = store.waits_for_tasks(issue.company_id, issue.id).await?;
    let takes_up = !only_says && ready.takes_up(state, actor, issue, is_waiting).await?;
    if takes_up {
        task_watchdogs::may_change(state, actor, issue).await?;
    }
    if ready.interrupt {
        // A run is stopped only for what can be said.
        let could = store.check_comment(&ready.of(issue)).await;
        could.map_err(comment_refused)?;
        interrupt(state, actor, issue).await?;
    }
    file_comment(state, actor, issue, ready, takes_up).await
}

pub(crate) fn comment_refused(err: StoreError) -> ApiError {
    match err {
        StoreError::InvalidData(field, why) if field == "attachment" => validation(why),
        StoreError::InvalidData(field, last) if field == ANSWERED_SINCE => {
            let last = Some(last).filter(|last| !last.is_empty());
            ApiError::detailed(
                StatusCode::CONFLICT,
                "Something was said since. Read the task before you answer.",
                "stale_reply_cursor",
                json!({ "latestCommentId": last }),
            )
        }
        err => err.into(),
    }
}

/// A comment that may be made, with who makes it.
pub(crate) struct ReadyComment {
    agent: Option<Uuid>,
    user: Option<String>,
    /// The person an agent speaks for.
    on_behalf_of: Option<String>,
    text: String,
    files: Vec<Uuid>,
    client_request_id: Option<String>,
    trust: WriteTrust,
    reopen: bool,
    resume: bool,
    interrupt: bool,
    program: Option<ProgramComment>,
    is_on_claim: bool,
    is_quiet: bool,
    is_later: bool,
}

impl ReadyComment {
    /// An agent without trust says it, so that it is not for all to read.
    pub(crate) fn is_quarantined(&self) -> bool {
        let trust = self.trust.source_trust.as_ref();
        trust.is_some_and(|trust| trust["disposition"] == "quarantined")
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    /// Whether it is to do more than to be read.
    fn asks_for_more(&self) -> bool {
        self.reopen || self.resume
    }

    /// Whether it puts the task back to work.
    async fn takes_up(
        &self,
        state: &AppState,
        actor: &Actor,
        issue: &Issue,
        is_waiting: bool,
    ) -> Result<bool, ApiError> {
        let asked = (self.reopen, self.resume);
        let is_trusted = self.trust.source_trust.is_none();
        takes_up_again(state, actor, issue, asked, is_trusted, is_waiting).await
    }

    pub(crate) fn of<'a>(&'a self, issue: &Issue) -> NewComment<'a> {
        NewComment {
            company: issue.company_id,
            issue: issue.id,
            agent: self.agent,
            user: self.user.as_deref(),
            run: self.trust.created_by_run_id,
            body: &self.text,
            client_request_id: self.client_request_id.as_deref(),
            source_trust: self.trust.source_trust.as_ref(),
            on_behalf_of: self.on_behalf_of.as_deref(),
            files: &self.files,
            program: self.program.as_ref(),
        }
    }
}

/// Everything about a comment that can be refused, before anything is saved.
pub(crate) async fn ready_comment(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    body: CommentBody,
) -> Result<ReadyComment, ApiError> {
    let text = body.body.unwrap_or_default();
    if text.trim().is_empty() {
        return Err(validation("body is required"));
    }
    if body.interrupt && !matches!(actor, Actor::Board { .. }) {
        return Err(ApiError::forbidden(
            "Only board users can interrupt active runs from issue comments",
        ));
    }
    // Else its run would be stopped, and none begin that hears this.
    if body.interrupt
        && let Some(agent) = issue.assignee_agent_id
        && !task_wakes::may_speak_for(state, actor, issue, agent).await
    {
        return Err(ApiError::forbidden(
            "Only who takes part in a private task can interrupt its run",
        ));
    }
    let files = files_in(body.attachment_ids.as_ref())?;
    // sourceTrust stamping (Phase 11 S1.3): the stored run is
    // the validated actor run; body `runId` is parsed for shape
    // compatibility but ignored for storage and trust.
    let _body_run_id = parse_opt_uuid(&body.run_id, "runId")?;
    // Run-identity D11 board conversation arm: on a
    // conversation issue a board caller must be the
    // conversation owner. Someone else's chat was already
    // concealed by `load_issue` (W2-17 D74); this refuses
    // chats that name no person.
    if matches!(actor, Actor::Board { .. }) && issue.conversation_agent_id.is_some() {
        let owner = issue.conversation_user_id.as_deref().map(str::trim);
        if owner != Some(board_user_id(actor).as_str()) {
            return Err(ApiError::forbidden(
                "Only the conversation owner can send messages or start a new session",
            ));
        }
    }
    // Run-identity D11 attribution spoof (agent only): any
    // body `onBehalfOfUserId` is rejected 422 with an audit
    // row before the write gates; board bodies ignore it.
    if let Actor::Agent {
        agent_id, run_id, ..
    } = actor
        && let Some(requested) = body.on_behalf_of_user_id.as_deref()
    {
        let requested = requested.trim();
        if requested.is_empty() {
            return Err(validation("onBehalfOfUserId must not be empty"));
        }
        state
            .store
            .log_activity(
                issue.company_id,
                "agent",
                &agent_id.to_string(),
                "issue.attribution_spoof_rejected",
                "issue",
                &issue.id.to_string(),
                Some(*agent_id),
                *run_id,
                &json!({
                    "identifier": issue.identifier,
                    "surface": "issue.comment.create",
                    "field": "onBehalfOfUserId",
                    "requestedValue": requested,
                    "derivedFrom": "authenticated_actor",
                }),
            )
            .await
            .map_err(ApiError::from)?;
        return Err(ApiError::detailed(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Responsible user cannot be chosen by the caller \
                 (Server-derived attribution). `onBehalfOfUserId` is derived \
                 from the authenticated actor, never from the request body \u{2014} \
                 an agent cannot pick the human whose authority it rides. \
                 The attempt was recorded in the audit log. \
                 Who can act: this agent itself: the write is allowed, \
                 only the chosen attribution is not. \
                 Try this: Remove `onBehalfOfUserId` from the request and \
                 retry; the server fills in the responsible user from your run.",
            "issue_write_attribution_spoof_rejected",
            json!({
                "code": "issue_write_attribution_spoof_rejected",
                "boundary": "Server-derived attribution",
                "whoCanAct": "this agent itself: the write is allowed, only the chosen attribution is not.",
                "sanctionedPath": "Remove `onBehalfOfUserId` from the request and retry; the server fills in the responsible user from your run.",
            }),
        ));
    }
    // Run-identity D11: read rule (404 conceal) then the
    // `issue:comment` decide (403), before trust and insert.
    match issue_write_gate(
        state,
        actor,
        issue,
        crate::services::authorization::DecideAction::IssueComment,
    )
    .await?
    {
        IssueWriteGate::Allowed => {}
        IssueWriteGate::ReadDenied => return Err(ApiError::not_found("issue not found")),
        IssueWriteGate::WriteDenied(message) => return Err(ApiError::forbidden(message)),
    }
    // Work on a task that is theirs for now is no talk on tasks of others.
    let holds_it = match actor {
        Actor::Agent { agent_id, .. } => state.store.holds_claim(issue.id, *agent_id).await?,
        _ => false,
    };
    let is_on_claim = body.is_on_claim || holds_it;
    if !is_on_claim {
        task_giving::may_reach(state, actor, issue.company_id, Some(issue)).await?;
    }
    let context = IssueTrustContext {
        issue_id: issue.id,
        company_id: issue.company_id,
        project_id: issue.project_id,
    };
    let trust = resolve_document_write_source_trust(&state.store, &context, actor).await;
    let (agent, user, on_behalf_of) = match actor {
        Actor::Agent {
            agent_id,
            responsible_user_id,
            ..
        } => {
            // Run-identity step 1 (D1): `"unknown"` is not a person.
            let person = responsible_user_id.trim();
            let is_nobody = ["", "unknown", crate::auth::EVERYBODY].contains(&person);
            let person = (!is_nobody).then(|| person.to_owned());
            (Some(*agent_id), None, person)
        }
        Actor::Board { .. } => (None, Some(board_user_id(actor)), None),
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    };
    Ok(ReadyComment {
        agent,
        user,
        on_behalf_of,
        text,
        files,
        client_request_id: body.client_request_id,
        trust: trust.map_err(|deny| ApiError::forbidden(deny.detail))?,
        reopen: body.reopen,
        resume: body.resume,
        interrupt: body.interrupt,
        program: body.program,
        is_on_claim,
        is_quiet: body.is_quiet,
        is_later: body.is_later,
    })
}

/// Save a comment and have who is to hear it do so. `takes_up` says whether it
/// puts the task back to work. Returns it as it is shown.
pub(crate) async fn file_comment(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    ready: ReadyComment,
    takes_up: bool,
) -> Result<Value, ApiError> {
    let made = state
        .store
        .create_comment_with_files(&ready.of(issue))
        .await;
    let comment_id = made.map_err(comment_refused)?;
    tell_of_comment(state, actor, issue, (comment_id, ready), takes_up).await
}

/// The rest of that for a comment that is saved.
pub(crate) async fn tell_of_comment(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    (comment_id, ready): (Uuid, ReadyComment),
    takes_up: bool,
) -> Result<Value, ApiError> {
    state.log_bell.ring(issue.company_id);
    let mut details = json!({ "commentId": comment_id, "identifier": issue.identifier });
    if let Some(program) = &ready.program {
        details["actorProfile"] = json!(program.actor.profile);
        details["internal"] = json!(program.is_internal);
    }
    if ready.is_on_claim {
        details["onClaim"] = json!(true);
    }
    let entity = ("issue", issue.id);
    let (company_id, action) = (issue.company_id, "issue.comment_added");
    note_change(state, actor, company_id, action, entity, &details).await;
    let taken_up_from = match takes_up {
        true => take_up_again(state, actor, issue).await,
        false => None,
    };
    // Before anybody is woken, who else would still see them open. What only
    // goes with something else, or was asked for before, was not said to end them.
    if !ready.is_quiet && !ready.is_later {
        outdate_questions(state, actor, issue, comment_id).await;
    }
    // As it is now, as somebody can have closed it or handed it on since.
    match state.store.get_issue(issue.id).await {
        Ok(_) if ready.is_quiet => {}
        Ok(now) => {
            let turn = (taken_up_from, ready.resume, ready.is_later);
            task_wakes::commented(state, actor, &now, comment_id, turn).await;
        }
        Err(err) => tracing::warn!(%err, issue = %issue.id, "nobody was woken for a comment"),
    }
    // RS1: sync this comment's references.
    sync_issue_references(
        state,
        issue.company_id,
        issue.id,
        "comment",
        &comment_id.to_string(),
        &ready.text,
    )
    .await?;
    let exposure = comment_exposure(state, actor, issue).await?;
    let comments = state
        .store
        .list_comments(issue.id)
        .await
        .map_err(ApiError::from)?;
    let comments = redact_comment_values(comments, exposure);
    let created = comments
        .into_iter()
        .find(|c| c.get("id").and_then(Value::as_str) == Some(comment_id.to_string().as_str()))
        .unwrap_or_else(|| json!({ "id": comment_id.to_string(), "issueId": issue.id.to_string(), "body": ready.text }));
    Ok(created)
}

/// Ends the questions that were not to outlast a comment of a person. The
/// comment is saved by then, so that a failure does not undo it.
pub(crate) async fn outdate_questions(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    comment: Uuid,
) {
    if !matches!(actor, Actor::Board { .. }) {
        return;
    }
    let company = issue.company_id;
    let ended = state.store.outdate_questions(company, issue.id, comment);
    let ended = match ended.await {
        Ok(ended) => ended,
        Err(err) => {
            tracing::warn!(%err, issue = %issue.id, "questions stay open after a comment");
            return;
        }
    };
    for question in ended {
        let details = json!({
            "identifier": issue.identifier,
            "interactionId": question["id"],
            "interactionKind": question["kind"],
            "interactionStatus": question["status"],
            "source": "issue.comment",
            "result": question["result"],
        });
        let (action, entity) = ("issue.thread_interaction_expired", ("issue", issue.id));
        note_change(state, actor, company, action, entity, &details).await;
    }
}

/// D: fetch one comment by id (issue gates first: 404/401 as usual).
async fn get_comment(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, comment_id)): Path<(String, String)>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let comment_id = path_uuid(&comment_id)?;
    let issue = load_issue(&state, &actor, id).await?;
    if !issue_read_allowed(&state, &actor, &issue).await? {
        return Err(ApiError::not_found("issue not found"));
    }
    let exposure = comment_exposure(&state, &actor, &issue).await?;
    let comments = state
        .store
        .list_comments(issue.id)
        .await
        .map_err(ApiError::from)?;
    let comments = redact_comment_values(comments, exposure);
    let comment = comments
        .iter()
        .find(|c| c.get("id").and_then(Value::as_str) == Some(comment_id.to_string().as_str()))
        .ok_or_else(|| ApiError::not_found(format!("comment {comment_id}")))?;
    Ok(json_response(StatusCode::OK, comment.clone()))
}

/// D: board-only checkout override; clears checkout/execution locks.
async fn force_release_issue(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let issue = load_issue(&state, &actor, id).await?;
    actor.require_board()?;
    state
        .store
        .force_release_issue(issue.id)
        .await
        .map_err(ApiError::from)?;
    let updated = state
        .store
        .get_issue(issue.id)
        .await
        .map_err(ApiError::from)?;
    let action = "issue.admin_force_release";
    note_status(&state, &actor, action, &issue, &updated).await;
    issue_response(&state, &actor, StatusCode::OK, &updated).await
}

async fn delete_comment(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, comment_id)): Path<(String, String)>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let comment_id = path_uuid(&comment_id)?;
    let issue = load_issue(&state, &actor, id).await?;
    // Run-identity D12: read + `issue:mutate` gate before the
    // comment lookup and author test (existence oracle
    // closed); the board arm below stays unconditional (O7).
    match issue_write_gate(
        &state,
        &actor,
        &issue,
        crate::services::authorization::DecideAction::IssueMutate,
    )
    .await?
    {
        IssueWriteGate::Allowed => {}
        IssueWriteGate::ReadDenied => return Err(ApiError::not_found("issue not found")),
        IssueWriteGate::WriteDenied(message) => return Err(ApiError::forbidden(message)),
    }
    let comments = state
        .store
        .list_comments(issue.id)
        .await
        .map_err(ApiError::from)?;
    let comment = comments
        .iter()
        .find(|c| c.get("id").and_then(Value::as_str) == Some(comment_id.to_string().as_str()))
        .ok_or_else(|| ApiError::not_found(format!("comment {comment_id}")))?;
    let (deleted_by_agent, deleted_by_user) = match &actor {
        Actor::Board { .. } => (None, Some(board_user_id(&actor))),
        Actor::Agent { agent_id, .. } => {
            let author = comment.get("authorAgentId").and_then(Value::as_str);
            if author != Some(agent_id.to_string().as_str()) {
                return Err(ApiError::forbidden(
                    "only the comment author or board may delete this comment",
                ));
            }
            (Some(*agent_id), None)
        }
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    };
    state
        .store
        .soft_delete_comment(comment_id, deleted_by_agent, deleted_by_user.as_deref())
        .await
        .map_err(ApiError::from)?;
    let details = json!({ "commentId": comment_id, "identifier": issue.identifier });
    let entity = ("issue", issue.id);
    let (company_id, action) = (issue.company_id, "issue.comment_deleted");
    note_change(&state, &actor, company_id, action, entity, &details).await;
    // RS1: comment deleted — clear its reference rows (empty text).
    sync_issue_references(
        &state,
        issue.company_id,
        issue.id,
        "comment",
        &comment_id.to_string(),
        "",
    )
    .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

// -- costs & budgets ---------------------------------------------------------

async fn cost_summary(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let (from, to) = parse_cost_report_range(&query, paperclip_domain::now())?;
    let period = (from.as_deref(), to.as_deref());
    let summary = state.store.cost_summary(cid, period).await?;
    Ok(json_response(StatusCode::OK, summary))
}

async fn costs_by_agent(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let (from, to) = parse_cost_report_range(&query, paperclip_domain::now())?;
    let period = (from.as_deref(), to.as_deref());
    let rows = state.store.costs_by_agent(cid, period).await?;
    Ok(json_response(StatusCode::OK, Value::Array(rows)))
}

/// Refuse a cost that an agent wants to record for work which is not its own:
/// its task is that of its run or one it was given, and its project that of
/// this task. People may record any.
async fn require_own_cost(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    (task, project): (Option<Uuid>, Option<Uuid>),
) -> Result<(), ApiError> {
    let Actor::Agent {
        agent_id, run_id, ..
    } = actor
    else {
        return Ok(());
    };
    if task.is_none() && project.is_none() {
        return Ok(());
    }
    let refused = || {
        Err(ApiError::forbidden(
            "agents may only record cost events for their own task and its project",
        ))
    };
    let at_work_on = match run_id {
        Some(run) => match state.store.get_run(*run).await {
            Ok(run) if run.agent_id == *agent_id => run.issue_id,
            Ok(_) | Err(paperclip_db::StoreError::NotFound(_)) => None,
            Err(err) => return Err(ApiError::from(err)),
        },
        None => None,
    };
    let Some(id) = task.or(at_work_on) else {
        return refused();
    };
    let own = match load_issue(state, actor, id).await {
        Ok(own) if own.company_id == company => own,
        Ok(_) | Err(ApiError::NotFound(_)) => return refused(),
        Err(err) => return Err(err),
    };
    let is_own = at_work_on == Some(own.id) || own.assignee_agent_id == Some(*agent_id);
    if !is_own || (project.is_some() && project != own.project_id) {
        return refused();
    }
    Ok(())
}

pub(crate) async fn create_cost_event(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<CostEventBody>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    // H4: an agent actor may only record costs against itself.
    let body_agent_id = parse_opt_uuid(&body.agent_id, "agentId")?;
    let agent_id = match &actor {
        Actor::Agent { agent_id: own, .. } => {
            if let Some(forged) = body_agent_id
                && forged != *own
            {
                return Err(ApiError::forbidden(
                    "agents may only record cost events for themselves",
                ));
            }
            Some(*own)
        }
        Actor::Board { .. } => body_agent_id,
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    };
    let key = body.idempotency_key.as_deref().unwrap_or_default();
    if paperclip_db::run_costs::is_of_run(key) {
        return Err(validation(
            "The heartbeat idempotency namespace is reserved for run receipts",
        ));
    }
    // M9: caps. amountCents <= 10_000_000 ($100k); amountSubCents <= 1e14.
    const MAX_AMOUNT_CENTS: f64 = 10_000_000.0;
    const MAX_AMOUNT_SUB_CENTS: i64 = 100_000_000_000_000;
    let amount_sub_cents = if let Some(sub) = body.amount_sub_cents {
        if sub < 0 {
            return Err(validation("amount must not be negative"));
        }
        if sub > MAX_AMOUNT_SUB_CENTS {
            return Err(validation("amountSubCents exceeds maximum allowed"));
        }
        sub
    } else if let Some(cents) = body.amount_cents {
        if !cents.is_finite() || cents < 0.0 {
            return Err(validation("amount must not be negative"));
        }
        if cents > MAX_AMOUNT_CENTS {
            return Err(validation("amountCents exceeds maximum allowed"));
        }
        let scaled = (cents * 10_000_000.0).round();
        if !scaled.is_finite() || scaled < 0.0 || scaled > MAX_AMOUNT_SUB_CENTS as f64 {
            return Err(validation("amount exceeds maximum allowed"));
        }
        scaled as i64
    } else {
        return Err(validation("amountSubCents or amountCents is required"));
    };
    let issue_id = parse_opt_uuid(&body.issue_id, "issueId")?;
    let project_id = parse_opt_uuid(&body.project_id, "projectId")?;
    require_own_cost(&state, &actor, cid, (issue_id, project_id)).await?;
    // H4: every referenced agent/issue/project must belong to cid.
    if let Some(target) = agent_id {
        match state.store.get_agent(target).await {
            Ok(found) if found.company_id == cid => {}
            Ok(_) | Err(paperclip_db::StoreError::NotFound(_)) => {
                return Err(ApiError::validation("agentId not found"));
            }
            Err(err) => return Err(ApiError::from(err)),
        }
    }
    if let Some(target) = issue_id {
        match state.store.get_issue(target).await {
            Ok(found) if found.company_id == cid => {}
            Ok(_) | Err(paperclip_db::StoreError::NotFound(_)) => {
                return Err(ApiError::validation("issueId not found"));
            }
            Err(err) => return Err(ApiError::from(err)),
        }
    }
    if let Some(target) = project_id {
        match state.store.get_project(target).await {
            Ok(found) if found.company_id == cid => {}
            Ok(_) | Err(paperclip_db::StoreError::NotFound(_)) => {
                return Err(ApiError::validation("projectId not found"));
            }
            Err(err) => return Err(ApiError::from(err)),
        }
    }
    let status = match &body.status {
        Some(raw) if !raw.trim().is_empty() => CostStatus::from_str(raw.trim())
            .map_err(|_| validation(format!("invalid status {raw:?}")))?,
        _ => CostStatus::Reported,
    };
    let goal_id = parse_opt_uuid(&body.goal_id, "goalId")?;
    let input_tokens = body.input_tokens.unwrap_or(0);
    let cached_input_tokens = body.cached_input_tokens.unwrap_or(0);
    let output_tokens = body.output_tokens.unwrap_or(0);
    if input_tokens < 0 || cached_input_tokens < 0 || output_tokens < 0 {
        return Err(validation("token counts must not be negative"));
    }
    let most = paperclip_db::run_costs::MOST_TOKENS;
    if input_tokens > most || cached_input_tokens > most || output_tokens > most {
        return Err(validation("token counts exceed the maximum allowed"));
    }
    let event = CostEvent {
        id: new_id(),
        company_id: cid,
        agent_id,
        issue_id,
        heartbeat_run_id: None,
        project_id,
        idempotency_key: body.idempotency_key.filter(|s| !s.is_empty()),
        status,
        amount_sub_cents,
        provider: body.provider.filter(|s| !s.is_empty()),
        model: body.model.filter(|s| !s.is_empty()),
        biller: body.biller.filter(|s| !s.is_empty()),
        billing_type: body.billing_type.filter(|s| !s.is_empty()),
        goal_id,
        responsible_user_id: body.responsible_user_id.filter(|s| !s.is_empty()),
        input_tokens,
        cached_input_tokens,
        output_tokens,
        occurred_at: now(),
        created_at: now(),
    };
    let id = state
        .store
        .record_cost(&event)
        .await
        .map_err(ApiError::from)?;
    crate::services::run_costs::judge(&state.store, cid).await;
    Ok(json_response(
        StatusCode::CREATED,
        json!({ "id": id.to_string() }),
    ))
}

// -- Phase 9 Tier B1 budget breakdowns (board-only reads) ------------------
//
// Range contract (upstream `costs.ts:42`–`:68` `parseCostDateRange` /
// `parseCostLimit`): `?period=all|month&from=&to=`; `all` forbids
// bounds; date-only bounds normalize to day start/end;
/// Canonical stamp format shared with the store (UTC, ms, `Z`):
/// lexical order equals chronological order.
fn fmt_cost_ts(value: time::OffsetDateTime) -> String {
    value
        .format(&time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
        ))
        .unwrap_or_default()
}

fn normalize_cost_bound(raw: &str, is_from: bool, field: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    // Date-only: normalize to T00:00:00Z / T23:59:59.999Z.
    if trimmed.len() == 10
        && let Ok(date) = time::Date::parse(
            trimmed,
            &time::macros::format_description!("[year]-[month]-[day]"),
        )
    {
        let suffix = if is_from {
            "T00:00:00.000Z"
        } else {
            "T23:59:59.999Z"
        };
        return Ok(format!(
            "{}{suffix}",
            date.format(&time::macros::format_description!("[year]-[month]-[day]"))
                .map_err(|_| validation(format!("invalid '{field}' date")))?
        ));
    }
    let parsed =
        time::OffsetDateTime::parse(trimmed, &time::format_description::well_known::Rfc3339)
            .map_err(|_| validation(format!("invalid '{field}' date")))?;
    Ok(fmt_cost_ts(parsed))
}

fn parse_cost_range(
    query: &HashMap<String, String>,
) -> Result<(Option<String>, Option<String>), ApiError> {
    let period = query.get("period").map(|s| s.as_str());
    match period {
        None | Some("all") | Some("month") => {}
        Some(_) => return Err(validation("invalid 'period'")),
    }
    let from_raw = query.get("from").filter(|s| !s.trim().is_empty());
    let to_raw = query.get("to").filter(|s| !s.trim().is_empty());
    if period == Some("all") {
        if from_raw.is_some() || to_raw.is_some() {
            return Err(validation("all-time period cannot have date bounds"));
        }
        return Ok((None, None));
    }
    if period == Some("month") {
        let now = time::OffsetDateTime::now_utc();
        let (year, month) = (now.year(), now.month());
        let first = time::Date::from_calendar_date(year, month, 1)
            .map_err(|_| validation("invalid 'period'"))?;
        let (next_year, next_month) = if month == time::Month::December {
            (year + 1, time::Month::January)
        } else {
            (year, month.next())
        };
        let next_first = time::Date::from_calendar_date(next_year, next_month, 1)
            .map_err(|_| validation("invalid 'period'"))?;
        let start = first.with_time(time::Time::MIDNIGHT).assume_utc();
        let end = next_first.with_time(time::Time::MIDNIGHT).assume_utc()
            - time::Duration::milliseconds(1);
        return Ok((Some(fmt_cost_ts(start)), Some(fmt_cost_ts(end))));
    }
    let from = match from_raw {
        Some(raw) => Some(normalize_cost_bound(raw, true, "from")?),
        None => None,
    };
    let to = match to_raw {
        Some(raw) => Some(normalize_cost_bound(raw, false, "to")?),
        None => None,
    };
    if let (Some(f), Some(t)) = (&from, &to) {
        let parse = |s: &str| {
            time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
        };
        if let (Ok(fp), Ok(tp)) = (parse(f), parse(t))
            && fp > tp
        {
            return Err(validation("from must not be after to"));
        }
    }
    Ok((from, to))
}

pub(crate) fn parse_cost_limit(query: &HashMap<String, String>) -> Result<usize, ApiError> {
    match query.get("limit") {
        None => Ok(100),
        Some(raw) if raw.trim().is_empty() => Ok(100),
        Some(raw) => {
            let parsed: i64 = raw
                .trim()
                .parse()
                .map_err(|_| validation("invalid 'limit' value"))?;
            if !(1..=500).contains(&parsed) {
                return Err(validation("invalid 'limit' value"));
            }
            Ok(parsed as usize)
        }
    }
}

/// How many rows of a report of costs are told: all, unless less is asked for.
/// Those that are left out would be missing from its sums.
fn most_costs(query: &HashMap<String, String>) -> Result<usize, ApiError> {
    let is_said = query.get("limit").is_some_and(|raw| !raw.trim().is_empty());
    if is_said {
        parse_cost_limit(query)
    } else {
        Ok(usize::MAX)
    }
}

/// Date bound for cost reports (W2-26): a calendar date begins at
/// UTC midnight, and as `to` it covers its whole day (in TS it ends
/// before that day); anything else must be RFC 3339 with an offset.
/// Failures are 400 `invalid '<field>' date` (the finance parser's
/// are 422).
fn report_date_bound(raw: &str, field: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    let invalid = || ApiError::bad_request(format!("invalid '{field}' date"));
    if trimmed.len() == 10
        && let Ok(date) = time::Date::parse(
            trimmed,
            &time::macros::format_description!("[year]-[month]-[day]"),
        )
    {
        let at = if field == "to" {
            "23:59:59.999"
        } else {
            "00:00:00.000"
        };
        return Ok(format!(
            "{}T{at}Z",
            date.format(&time::macros::format_description!("[year]-[month]-[day]"))
                .map_err(|_| invalid())?
        ));
    }
    let parsed =
        time::OffsetDateTime::parse(trimmed, &time::format_description::well_known::Rfc3339)
            .map_err(|_| invalid())?;
    Ok(fmt_cost_ts(parsed))
}

/// Range parser for the W2-26 cost reports: `period=all` forbids
/// any `from`/`to` key (even empty); without explicit bounds the
/// range defaults to the UTC month start through `as_of`; a
/// single supplied bound leaves the other side unbounded. All
/// failures are 400s with the TS texts.
pub(crate) fn parse_cost_report_range(
    query: &HashMap<String, String>,
    as_of: time::OffsetDateTime,
) -> Result<(Option<String>, Option<String>), ApiError> {
    let period = match query.get("period") {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed == "all" {
                Some("all")
            } else if trimmed == "month" {
                Some("month")
            } else {
                return Err(ApiError::bad_request("invalid 'period'"));
            }
        }
    };
    if period == Some("all") {
        if query.contains_key("from") || query.contains_key("to") {
            return Err(ApiError::bad_request(
                "all-time period cannot have date bounds",
            ));
        }
        return Ok((None, None));
    }
    let from = match query.get("from") {
        None => None,
        Some(raw) => Some(report_date_bound(raw, "from")?),
    };
    let to = match query.get("to") {
        None => None,
        Some(raw) => Some(report_date_bound(raw, "to")?),
    };
    if let (Some(f), Some(t)) = (&from, &to) {
        let parse = |s: &str| {
            time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
        };
        if let (Ok(fp), Ok(tp)) = (parse(f), parse(t))
            && fp > tp
        {
            return Err(ApiError::bad_request("from must not be after to"));
        }
    }
    if from.is_none() && to.is_none() {
        let first = time::Date::from_calendar_date(as_of.year(), as_of.month(), 1)
            .map_err(|_| ApiError::bad_request("invalid 'period'"))?;
        let start = first.with_time(time::Time::MIDNIGHT).assume_utc();
        return Ok((Some(fmt_cost_ts(start)), Some(fmt_cost_ts(as_of))));
    }
    Ok((from, to))
}

fn cost_query_params(
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> Result<HashMap<String, String>, ApiError> {
    query
        .map(|Query(params)| params)
        .map_err(|_| ApiError::bad_request("Invalid cost query"))
}

/// Board + company gate for the cost reports (W2-26): parse the
/// company id, require board, require company access, then
/// require the company to exist. Absence is concealed as the
/// same 404 `resource not found`.
async fn require_cost_company(
    state: &AppState,
    actor: &Actor,
    raw_cid: &str,
) -> Result<Uuid, ApiError> {
    let cid = path_uuid(raw_cid)?;
    actor.require_board()?;
    if !actor.can_access_company(cid) {
        return Err(ApiError::not_found("resource not found"));
    }
    match state.store.get_company(cid).await {
        Ok(_) => Ok(cid),
        Err(paperclip_db::StoreError::NotFound(_)) => {
            Err(ApiError::not_found("resource not found"))
        }
        Err(err) => Err(ApiError::from(err)),
    }
}

/// `canRetry` for the data-quality report (W2-26): false only for
/// a company viewer by active membership role.
async fn cost_can_retry(state: &AppState, actor: &Actor, cid: Uuid) -> Result<bool, ApiError> {
    let Actor::Board { user_id, .. } = actor else {
        return Ok(true);
    };
    let role = state
        .store
        .get_active_user_company_role(cid, *user_id)
        .await
        .map_err(ApiError::from)?;
    Ok(!matches!(&role, Some(Some(role)) if role == "viewer"))
}

/// Tree readability actor with the local-implicit board promoted
/// to instance admin (the `routes_feedback_reads` pattern).
fn cost_board_actor(actor: &Actor) -> Option<TreeControlActor> {
    let Actor::Board {
        source,
        instance_admin,
        ..
    } = actor
    else {
        return None;
    };
    Some(TreeControlActor {
        user_id: board_user_id(actor),
        instance_admin: *instance_admin || matches!(source, BoardSource::LocalImplicit),
    })
}

/// Readable included subtree for `root_id` (W2-26): traverse the
/// cost tree, pruning every subtree whose root is unreadable.
/// An unreadable or absent root is a 404; `exclude_root` drops
/// the root itself after traversal.
async fn readable_cost_issue_ids(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    root_id: Uuid,
    exclude_root: bool,
) -> Result<BTreeSet<Uuid>, ApiError> {
    let board =
        cost_board_actor(actor).ok_or_else(|| ApiError::forbidden("board access required"))?;
    let pairs = state
        .store
        .issue_cost_tree(company_id, root_id)
        .await
        .map_err(ApiError::from)?;
    if pairs.is_empty() {
        return Err(cost_issue_not_found());
    }
    let candidates: BTreeSet<Uuid> = pairs.iter().map(|(id, _)| *id).collect();
    let readable = state
        .store
        .readable_tree_issues(company_id, &board, &candidates)
        .await
        .map_err(ApiError::from)?;
    if !readable.contains(&root_id) {
        return Err(cost_issue_not_found());
    }
    let mut children: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for (id, parent) in &pairs {
        if let Some(parent_id) = parent {
            children.entry(*parent_id).or_default().push(*id);
        }
    }
    let mut included = BTreeSet::new();
    let mut stack = vec![root_id];
    while let Some(id) = stack.pop() {
        if !readable.contains(&id) || !included.insert(id) {
            continue;
        }
        if let Some(kids) = children.get(&id) {
            stack.extend(kids.iter().copied());
        }
    }
    if exclude_root {
        included.remove(&root_id);
    }
    Ok(included)
}

fn cost_issue_not_found() -> ApiError {
    ApiError::not_found("issue not found")
}

/// Resolve a UUID or issue identifier for the cost-summary routes
/// (W2-26): trim + uppercase identifiers, validate the identifier
/// shape, and answer every failure as 404 `issue not found`.
async fn resolve_cost_issue(state: &AppState, raw_ref: &str) -> Result<Issue, ApiError> {
    let normalized = raw_ref.trim().to_uppercase();
    let found = if let Ok(id) = Uuid::parse_str(&normalized) {
        state.store.get_issue(id).await
    } else {
        let valid_identifier = match normalized.split_once('-') {
            Some((prefix, suffix)) => {
                !prefix.is_empty()
                    && prefix
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphabetic())
                    && prefix.chars().all(|c| c.is_ascii_alphanumeric())
                    && !suffix.is_empty()
                    && suffix.chars().all(|c| c.is_ascii_digit())
            }
            None => false,
        };
        if !valid_identifier {
            return Err(cost_issue_not_found());
        }
        state.store.get_issue_by_ref(&normalized).await
    };
    found.map_err(|err| match err {
        paperclip_db::StoreError::NotFound(_) => cost_issue_not_found(),
        other => ApiError::from(other),
    })
}

fn pick_rollup_keys(value: &Value, keys: &[&str]) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(object) = value.as_object() {
        for key in keys {
            if let Some(entry) = object.get(*key) {
                out.insert((*key).to_owned(), entry.clone());
            }
        }
    }
    Value::Object(out)
}

const COST_ROLLUP_ORIGINAL_KEYS: [&str; 11] = [
    "issueId",
    "issueCount",
    "includeDescendants",
    "eventCount",
    "costCents",
    "costCentsExact",
    "inputTokens",
    "cachedInputTokens",
    "outputTokens",
    "runCount",
    "runtimeMs",
];

const COST_ROLLUP_LEGACY_KEYS: [&str; 10] = [
    "issueId",
    "issueCount",
    "includeDescendants",
    "eventCount",
    "inputTokens",
    "cachedInputTokens",
    "outputTokens",
    "amountSubCents",
    "spendCentsExact",
    "spendCents",
];

fn require_board_company(actor: &Actor, cid: Uuid) -> Result<(), ApiError> {
    actor.require_board()?;
    actor.require_company(cid)
}

async fn costs_by_agent_model(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let (from, to) = parse_cost_report_range(&query, paperclip_domain::now())?;
    let most = most_costs(&query)?;
    let mut rows = state
        .store
        .costs_by_agent_model(cid, from.as_deref(), to.as_deref())
        .await
        .map_err(ApiError::from)?;
    rows.truncate(most);
    Ok(json_response(StatusCode::OK, Value::Array(rows)))
}

async fn costs_by_provider(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let (from, to) = parse_cost_report_range(&query, paperclip_domain::now())?;
    let most = most_costs(&query)?;
    let mut rows = state
        .store
        .costs_by_provider(cid, (from.as_deref(), to.as_deref()))
        .await
        .map_err(ApiError::from)?;
    rows.truncate(most);
    Ok(json_response(StatusCode::OK, Value::Array(rows)))
}

async fn costs_by_biller(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let (from, to) = parse_cost_report_range(&query, paperclip_domain::now())?;
    let most = most_costs(&query)?;
    let mut rows = state
        .store
        .costs_by_biller(cid, (from.as_deref(), to.as_deref()))
        .await
        .map_err(ApiError::from)?;
    rows.truncate(most);
    Ok(json_response(StatusCode::OK, Value::Array(rows)))
}

async fn costs_by_project(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let (from, to) = parse_cost_report_range(&query, paperclip_domain::now())?;
    let most = most_costs(&query)?;
    let scope =
        read_scope(&actor).ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    let mut rows = state
        .store
        .costs_by_project(cid, &scope, from.as_deref(), to.as_deref())
        .await
        .map_err(ApiError::from)?;
    rows.truncate(most);
    Ok(json_response(StatusCode::OK, Value::Array(rows)))
}

async fn cost_window_spend(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let rows = state
        .store
        .window_spend(cid)
        .await
        .map_err(ApiError::from)?;
    Ok(json_response(StatusCode::OK, Value::Array(rows)))
}

async fn company_costs_by_user(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> HandlerResult {
    let cid = require_cost_company(&state, &actor, &cid).await?;
    let params = cost_query_params(query)?;
    let as_of = time::OffsetDateTime::now_utc();
    let (from, to) = parse_cost_report_range(&params, as_of)?;
    let report = state
        .store
        .costs_by_user(cid, from.as_deref(), to.as_deref())
        .await
        .map_err(ApiError::from)?;
    Ok(json_response(StatusCode::OK, report))
}

async fn company_cost_data_quality(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> HandlerResult {
    let cid = require_cost_company(&state, &actor, &cid).await?;
    let params = cost_query_params(query)?;
    let as_of = time::OffsetDateTime::now_utc();
    let (from, to) = parse_cost_report_range(&params, as_of)?;
    let can_retry = cost_can_retry(&state, &actor, cid).await?;
    let report = state
        .store
        .cost_data_quality(cid, from.as_deref(), to.as_deref(), as_of, can_retry)
        .await
        .map_err(ApiError::from)?;
    Ok(json_response(StatusCode::OK, report))
}

async fn issue_cost_subtree(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> HandlerResult {
    actor.require_board()?;
    let issue = resolve_cost_issue(&state, &id).await?;
    if !actor.can_access_company(issue.company_id) {
        return Err(cost_issue_not_found());
    }
    let params = cost_query_params(query)?;
    let exclude_root = params
        .get("excludeRoot")
        .is_some_and(|v| v == "true" || v == "1");
    let included =
        readable_cost_issue_ids(&state, &actor, issue.company_id, issue.id, exclude_root).await?;
    let rollup = state
        .store
        .issue_cost_rollup(
            issue.company_id,
            issue.id,
            &included,
            time::OffsetDateTime::now_utc(),
        )
        .await
        .map_err(ApiError::from)?;
    Ok(json_response(
        StatusCode::OK,
        pick_rollup_keys(&rollup, &COST_ROLLUP_ORIGINAL_KEYS),
    ))
}

async fn issue_cost_summary(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, issue_id)): Path<(String, String)>,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let params = cost_query_params(query)?;
    let issue = resolve_cost_issue(&state, &issue_id).await?;
    if issue.company_id != cid {
        return Err(cost_issue_not_found());
    }
    if params
        .get("excludeRoot")
        .is_some_and(|v| v == "true" || v == "1")
    {
        let included = readable_cost_issue_ids(&state, &actor, cid, issue.id, true).await?;
        let rollup = state
            .store
            .issue_cost_rollup(cid, issue.id, &included, time::OffsetDateTime::now_utc())
            .await
            .map_err(ApiError::from)?;
        return Ok(json_response(
            StatusCode::OK,
            pick_rollup_keys(&rollup, &COST_ROLLUP_LEGACY_KEYS),
        ));
    }
    let board =
        cost_board_actor(&actor).ok_or_else(|| ApiError::forbidden("board access required"))?;
    let readable = state
        .store
        .readable_tree_issues(cid, &board, &BTreeSet::from([issue.id]))
        .await
        .map_err(ApiError::from)?;
    if !readable.contains(&issue.id) {
        return Err(cost_issue_not_found());
    }
    let summary = state
        .store
        .issue_cost_summary(cid, issue.id)
        .await
        .map_err(ApiError::from)?;
    Ok(json_response(StatusCode::OK, summary))
}

// -- Phase 10 Tier B2 finance events (board-only) -------------------------
//
// `record_finance_event` ports the upstream validator + service
// store-side (enums, money scaler, receipt hash, idempotency,
// belongs checks, provider_cost_report exclusion). The handler
// pins the wire contract: strict body keys, required RFC3339
// `occurredAt`, client-set `metadata.source =
// 'provider_cost_report'` refused 422, and store `InvalidData`
// mapped to 422 (Conflict → 409, NotFound → 404 via `ApiError`).
// Reads reuse the B1 range/limit contract; an absent bound maps
// to the lexical sentinels the store range compare expects.

const FINANCE_BODY_KEYS: [&str; 21] = [
    "idempotencyKey",
    "agentId",
    "issueId",
    "projectId",
    "goalId",
    "heartbeatRunId",
    "costEventId",
    "billingCode",
    "description",
    "eventKind",
    "direction",
    "biller",
    "provider",
    "executionAdapterType",
    "pricingTier",
    "region",
    "model",
    "quantity",
    "unit",
    "amountCents",
    "currency",
];

/// Finance store errors → wire: validation-grade `InvalidData`
/// is a 422 here (the store validated client input), not a 500.
fn finance_store_error(err: paperclip_db::StoreError) -> ApiError {
    match err {
        paperclip_db::StoreError::InvalidData(field, message) => {
            ApiError::validation(format!("{field}: {message}"))
        }
        other => ApiError::from(other),
    }
}

fn finance_range(query: &HashMap<String, String>) -> Result<(String, String, usize), ApiError> {
    let (from, to) = parse_cost_range(query)?;
    let limit = parse_cost_limit(query)?;
    Ok((
        from.unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned()),
        to.unwrap_or_else(|| "9999-12-31T23:59:59.999Z".to_owned()),
        limit,
    ))
}

async fn create_finance_event(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let Some(record) = body.as_object() else {
        return Err(validation("request body must be a JSON object"));
    };
    for key in record.keys() {
        if !FINANCE_BODY_KEYS.contains(&key.as_str())
            && !matches!(
                key.as_str(),
                "estimated" | "externalInvoiceId" | "metadataJson" | "occurredAt"
            )
        {
            return Err(validation(format!("unknown field '{key}'")));
        }
    }
    let occurred_at = record
        .get("occurredAt")
        .and_then(Value::as_str)
        .ok_or_else(|| validation("occurredAt is required"))?;
    time::OffsetDateTime::parse(occurred_at, &time::format_description::well_known::Rfc3339)
        .map_err(|_| validation("occurredAt must be an RFC3339 datetime"))?;
    if record
        .get("metadataJson")
        .and_then(|meta| meta.get("source"))
        .and_then(Value::as_str)
        == Some("provider_cost_report")
    {
        return Err(validation(
            "metadataJson.source provider_cost_report is server-forced",
        ));
    }
    let event = state
        .store
        .record_finance_event(cid, &body)
        .await
        .map_err(finance_store_error)?;
    Ok(json_response(StatusCode::CREATED, event))
}

async fn finance_summary(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let (from, to, _limit) = finance_range(&query)?;
    let summary = state
        .store
        .finance_summary(cid, &from, &to)
        .await
        .map_err(finance_store_error)?;
    Ok(json_response(StatusCode::OK, summary))
}

async fn finance_by_biller(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let (from, to, limit) = finance_range(&query)?;
    let mut rows = state
        .store
        .finance_by_biller(cid, &from, &to)
        .await
        .map_err(finance_store_error)?;
    if let Some(array) = rows.as_array_mut() {
        array.truncate(limit);
    }
    Ok(json_response(StatusCode::OK, rows))
}

async fn finance_by_kind(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let (from, to, limit) = finance_range(&query)?;
    let mut rows = state
        .store
        .finance_by_kind(cid, &from, &to)
        .await
        .map_err(finance_store_error)?;
    if let Some(array) = rows.as_array_mut() {
        array.truncate(limit);
    }
    Ok(json_response(StatusCode::OK, rows))
}

/// Amounts stay, so totals hold; what they were spent on is named only
/// to whoever may read it (D78).
async fn blank_hidden_finance_work(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    rows: &mut [Value],
) -> Result<(), ApiError> {
    let named = |row: &Value| {
        ["issueId", "projectId", "heartbeatRunId"]
            .iter()
            .filter(|key| row[**key].is_string())
            .count()
    };
    let before: Vec<usize> = rows.iter().map(&named).collect();
    blank_hidden_references(
        &state.store,
        actor,
        company_id,
        rows,
        &["issueId"],
        &["projectId"],
    )
    .await?;
    blank_hidden_runs(&state.store, actor, company_id, rows, "heartbeatRunId").await?;
    for (row, before) in rows.iter_mut().zip(before) {
        if named(row) < before {
            for key in ["description", "metadataJson"] {
                row[key] = Value::Null;
            }
        }
    }
    Ok(())
}

async fn list_finance_events_route(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let (from, to, limit) = finance_range(&query)?;
    let mut rows = state
        .store
        .list_finance_events(cid, &from, &to, limit as i64)
        .await
        .map_err(finance_store_error)?;
    if let Some(rows) = rows.as_array_mut() {
        blank_hidden_finance_work(&state, &actor, cid, rows).await?;
    }
    Ok(json_response(StatusCode::OK, rows))
}

// -- activity ----------------------------------------------------------------

async fn list_activity(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let limit: i64 = match query.get("limit") {
        Some(raw) => {
            let parsed: i64 = raw
                .trim()
                .parse()
                .map_err(|_| validation("limit must be an integer"))?;
            if parsed < 1 {
                return Err(validation("limit must be positive"));
            }
            parsed.min(500)
        }
        None => 100,
    };
    let scope =
        read_scope(&actor).ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    let rows = state
        .store
        .list_activity(cid, &scope, limit)
        .await
        .map_err(ApiError::from)?;
    let kept = keep_visible_skills(&state, &actor, cid, rows).await?;
    Ok(json_response(StatusCode::OK, Value::Array(kept)))
}

/// Leave out feed entries about skills the caller may not see.
pub(crate) async fn keep_visible_skills(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    rows: Vec<Value>,
) -> Result<Vec<Value>, ApiError> {
    // Visibility post-filter (Phase 35 E35-9; upstream
    // `activityCondition`, `skill-access.ts:58-71`): the
    // HTTP handler always has an actor, so upstream's
    // no-actor⇒true arm is unreachable here (pinned, no
    // fake branch). `company_skill` rows keep only when
    // the entity skill is visible (absent skill ⇒ drop,
    // the EXISTS arm); `company_skill_source` rows keep
    // only when the entity id is in the visible set
    // (unrestricted ⇒ keep all; DenyAll ⇒ drop all). Entries
    // about tasks and projects were filtered in the query.
    let mut visibility: Option<crate::services::skill_access::SkillVisibility> = None;
    let mut source_ids: Option<Option<std::collections::HashSet<Uuid>>> = None;
    let mut kept: Vec<Value> = Vec::with_capacity(rows.len());
    for row in rows {
        let entity_type = row.get("entityType").and_then(Value::as_str).unwrap_or("");
        let entity_id = row.get("entityId").and_then(Value::as_str).unwrap_or("");
        let keep = match entity_type {
            "company_skill" => {
                let visible = match &visibility {
                    Some(visible) => visible,
                    None => {
                        visibility = Some(
                            crate::services::skill_access::skill_visibility(
                                &state.store,
                                Some(actor),
                                cid,
                            )
                            .await
                            .map_err(ApiError::from)?,
                        );
                        visibility.as_ref().expect("visibility set above")
                    }
                };
                // Absent (NotFound) or unparseable skill
                // id: EXISTS arm drops the row. Other
                // store errors propagate.
                let skill_row = match Uuid::parse_str(entity_id) {
                    Ok(skill_id) => match state.store.get_company_skill(cid, skill_id).await {
                        Ok(skill) => Some(skill),
                        Err(paperclip_db::StoreError::NotFound(_)) => None,
                        Err(error) => return Err(ApiError::from(error)),
                    },
                    Err(_) => None,
                };
                skill_row.is_some_and(|skill| {
                    crate::services::skill_access::skill_visible(visible, &skill)
                })
            }
            "company_skill_source" => {
                let ids = match &source_ids {
                    Some(ids) => ids,
                    None => {
                        source_ids = Some(
                            crate::services::skill_access::visible_source_ids(
                                &state.store,
                                Some(actor),
                                cid,
                            )
                            .await
                            .map_err(ApiError::from)?,
                        );
                        source_ids.as_ref().expect("source ids set above")
                    }
                };
                match ids {
                    None => true,
                    Some(ids) => Uuid::parse_str(entity_id).is_ok_and(|id| ids.contains(&id)),
                }
            }
            _ => true,
        };
        if keep {
            kept.push(row);
        }
    }
    Ok(kept)
}

/// Leave out of feed entries the parent and project of a task where the
/// caller may not read those, as the task's own answer does (D75).
pub(crate) async fn redact_entry_places(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    rows: &mut [Value],
) -> Result<(), ApiError> {
    let mut details: Vec<Value> = rows
        .iter_mut()
        .map(|row| row.get_mut("details").map(Value::take).unwrap_or_default())
        .collect();
    let mut redacted = redact_issue_references(&state.store, actor, company_id, &mut details).await;
    if redacted.is_ok() {
        redacted = task_blockers::drop_hidden(state, actor, company_id, &mut details).await;
    }
    for (row, details) in rows.iter_mut().zip(details) {
        row["details"] = details;
    }
    redacted
}

async fn create_activity(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<ActivityBody>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let action = body.action.unwrap_or_default();
    let entity_type = body.entity_type.unwrap_or_default();
    let entity_id = body.entity_id.unwrap_or_default();
    if action.trim().is_empty() || entity_type.trim().is_empty() || entity_id.trim().is_empty() {
        return Err(validation("action, entityType, and entityId are required"));
    }
    let (actor_type, actor_id, agent_id) = match &actor {
        Actor::Agent { agent_id: aid, .. } => ("agent", aid.to_string(), Some(*aid)),
        Actor::Board { .. } => ("board", board_user_id(&actor), None),
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    };
    state
        .store
        .log_activity(
            cid,
            actor_type,
            &actor_id,
            &action,
            &entity_type,
            &entity_id,
            agent_id,
            actor.run_id(),
            &body.details.clone().unwrap_or_else(|| json!({})),
        )
        .await
        .map_err(ApiError::from)?;
    Ok(json_response(StatusCode::CREATED, json!({ "ok": true })))
}

// -- dashboard ---------------------------------------------------------------

async fn dashboard(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let company = state.store.get_company(cid).await.map_err(ApiError::from)?;
    let agents = state.store.list_agents(cid).await.map_err(ApiError::from)?;
    let scope =
        read_scope(&actor).ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    let issue_counts = state
        .store
        .count_readable_issues(cid, &scope)
        .await
        .map_err(ApiError::from)?;
    let spent = state
        .store
        .spent_this_month(cid)
        .await
        .map_err(ApiError::from)?;
    let mut agent_counts: HashMap<String, i64> = HashMap::new();
    for agent in &agents {
        *agent_counts
            .entry(agent.status.as_str().to_owned())
            .or_insert(0) += 1;
    }
    let company_value = serde_json::to_value(&company)
        .map_err(|e| ApiError::internal(format!("company serialize: {e}")))?;
    Ok(json_response(
        StatusCode::OK,
        json!({
            "company": company_value,
            "agentCounts": agent_counts,
            "issueCounts": issue_counts,
            "spentThisMonthSubCents": spent,
            "budgetMonthlyCents": company.budget_monthly_cents,
        }),
    ))
}

// -- Phase 13 T3: diagnostics/activity/recent/presence -------------------
//
// Contract `docs/plans/2026-12-09-phase13-contract.md` T3 (waves
// A+B here; verdicts live in `routes_mcp4`). Recorded divergences
// (all loud, never silent): dependency readiness ported MINUS the
// workspace-finalize barrier (`pendingFinalize` always `[]`);
// conversation branch of recent-comments always false (no
// conversation columns); wake events mapped from the store
// merged projection (reason/coalesced/claimed/finished/error and
// run-kind rows have no upstream event counterpart — see
// `p13_map_wakes`); subtree edge timestamps null (store nodes
// carry no `createdAt`).

const P13_MAX_BLOCKERS: usize = 100;
const P13_WAKE_MAX_REQUESTS: usize = 50;
const P13_WAKE_MAX_ACTIVITY: usize = 50;
const P13_WAKE_LOOKBACK_DAYS: i64 = 14;
const P13_SUBTREE_MAX_DEPTH: i64 = 8;
const P13_SUBTREE_MAX_NODES: i64 = 100;
const P13_SUBTREE_MAX_BLOCKERS_PER_NODE: usize = 20;
const P13_SUBTREE_MAX_WAKES_PER_NODE: usize = 5;
const P13_SUBTREE_MAX_ACTIVITY_PER_NODE: usize = 5;

/// T3 store errors → wire: validation-grade `InvalidData` is a
/// 422 here (the store validated client input), not a 500.
fn p13_store_error(err: paperclip_db::StoreError) -> ApiError {
    match err {
        paperclip_db::StoreError::InvalidData(field, message) => {
            ApiError::validation(format!("{field}: {message}"))
        }
        other => ApiError::from(other),
    }
}

fn p13_bad_request(message: impl Into<String>) -> Response {
    json_response(StatusCode::BAD_REQUEST, json!({ "error": message.into() }))
}

/// Internal diagnostic IDs are reserved for the local board and
/// actors with effective instance-administrator access.
fn p13_include_internal_ids(actor: &Actor) -> bool {
    matches!(
        actor,
        Actor::Board {
            instance_admin: true,
            ..
        } | Actor::Board {
            source: crate::auth::BoardSource::LocalImplicit,
            ..
        }
    )
}

/// Diagnostic summary shape (`toIssueBlockerDiagnosticSummary`).
fn p13_issue_summary(issue: &Issue) -> Value {
    json!({
        "id": issue.id,
        "identifier": issue.identifier,
        "title": issue.title,
        "status": issue.status.as_str(),
        "priority": issue.priority.as_str(),
        "assigneeAgentId": issue.assignee_agent_id,
        "assigneeUserId": issue.assignee_user_id,
    })
}

fn p13_label(summary: &Value) -> String {
    match summary.get("identifier").and_then(Value::as_str) {
        Some(identifier) if !identifier.is_empty() => identifier.to_owned(),
        _ => summary
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    }
}

/// Blocker diagnosis text (upstream `buildIssueBlockerDiagnosis`,
/// `pendingFinalize` always empty per the recorded divergence).
fn p13_blocker_diagnosis(
    issue: &Value,
    blockers: &[Value],
    readiness: Option<&Value>,
    omitted: usize,
    truncated: bool,
    max_blockers: usize,
) -> Option<String> {
    let label = p13_label(issue);
    if truncated {
        return Some(format!(
            "Blocker diagnostics for {label} are truncated at {max_blockers} blockers, so readiness is not reported."
        ));
    }
    if omitted > 0 {
        return Some(format!(
            "One or more blockers for {label} are outside this actor's authorization boundary, so this diagnosis only covers visible blockers."
        ));
    }
    if blockers.is_empty() {
        return if issue.get("status").and_then(Value::as_str) == Some("blocked") {
            Some(format!(
                "{label} is blocked but has no first-class blocker relations."
            ))
        } else {
            None
        };
    }
    if let Some(cancelled) = blockers
        .iter()
        .find(|b| b.get("status").and_then(Value::as_str) == Some("cancelled"))
    {
        return Some(format!(
            "{label} is blocked by {}, which is cancelled; cancelled blockers do not resolve until the blocker relation is removed or replaced.",
            p13_label(cancelled)
        ));
    }
    if let Some(unresolved) = blockers
        .iter()
        .find(|b| b.get("isUnresolved").and_then(Value::as_bool) == Some(true))
    {
        let status = unresolved
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        return Some(format!(
            "{label} is blocked by {}, which is {status}.",
            p13_label(unresolved)
        ));
    }
    let ready = readiness
        .and_then(|r| r.get("isDependencyReady"))
        .and_then(Value::as_bool)
        == Some(true);
    if ready && issue.get("status").and_then(Value::as_str) == Some("blocked") {
        return Some(format!(
            "All blockers for {label} are resolved, but the issue is still blocked; this is likely a stale blocker hold."
        ));
    }
    if ready {
        return Some(format!("All blockers for {label} are resolved."));
    }
    None
}

/// Full blocker-diagnostics response (upstream
/// `buildIssueBlockerDiagnosticsResponse`) over the blockers this
/// caller may read. `omitted` counts the others: readiness is null
/// unless every blocker is visible, and the count when truncated.
fn p13_blocker_response(
    issue: &Value,
    rows: &[Value],
    omitted: usize,
    truncated: bool,
    max_blockers: usize,
) -> Value {
    let issue_status = issue
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut unresolved_ids: Vec<Value> = Vec::new();
    let mut blockers: Vec<Value> = Vec::with_capacity(rows.len());
    for row in rows {
        let status = row
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let is_unresolved = status != "done";
        if is_unresolved {
            unresolved_ids.push(row.get("id").cloned().unwrap_or(Value::Null));
        }
        let mut flags: Vec<Value> = Vec::new();
        if issue_status == "blocked" && status == "done" {
            flags.push(json!("done_but_blocking"));
        }
        if status == "cancelled" {
            flags.push(json!("cancelled_blocker_in_set"));
        }
        blockers.push(json!({
            "id": row.get("id").cloned().unwrap_or(Value::Null),
            "identifier": row.get("identifier").cloned().unwrap_or(Value::Null),
            "title": row.get("title").cloned().unwrap_or(Value::Null),
            "status": row.get("status").cloned().unwrap_or(Value::Null),
            "priority": row.get("priority").cloned().unwrap_or(Value::Null),
            "assigneeAgentId": row.get("assigneeAgentId").cloned().unwrap_or(Value::Null),
            "assigneeUserId": row.get("assigneeUserId").cloned().unwrap_or(Value::Null),
            "isUnresolved": is_unresolved,
            "isPendingFinalize": false,
            "isDependencyReady": status == "done",
            "flags": flags,
        }));
    }
    let readiness = if truncated || omitted > 0 {
        Value::Null
    } else {
        json!({
            "allBlockersDone": unresolved_ids.is_empty(),
            "isDependencyReady": unresolved_ids.is_empty(),
            "unresolvedBlockerCount": unresolved_ids.len(),
            "pendingFinalizeBlockerCount": 0,
        })
    };
    let reported: Value = if truncated {
        Value::Null
    } else {
        json!(omitted)
    };
    let diagnosis = p13_blocker_diagnosis(
        issue,
        &blockers,
        Some(&readiness),
        omitted,
        truncated,
        max_blockers,
    );
    json!({
        "issue": issue.clone(),
        "diagnosis": diagnosis,
        "readiness": readiness,
        "blockers": blockers,
        "omittedUnauthorizedBlockerCount": reported,
        "truncated": truncated,
        "caps": { "maxBlockers": max_blockers },
    })
}

/// Store blocker diagnostics for one issue mapped onto the
/// upstream builder (per-node cap for subtree rows).
async fn p13_blocker_response_for(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    summary: &Value,
    issue_id: Uuid,
    max_blockers: usize,
) -> Result<Value, ApiError> {
    let raw = state
        .store
        .get_blocker_diagnostics(company_id, issue_id)
        .await
        .map_err(p13_store_error)?;
    let rows = raw
        .get("blockers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let omitted = raw.get("omittedCount").and_then(Value::as_i64).unwrap_or(0);
    let shown_total = rows.len() as i64 + omitted;
    let truncated = shown_total > max_blockers as i64;
    let shown: Vec<Value> = rows.into_iter().take(max_blockers).collect();
    let shown_count = shown.len();
    let visible = retain_readable_issues(&state.store, actor, company_id, "id", shown).await?;
    Ok(p13_blocker_response(
        summary,
        &visible,
        shown_count - visible.len(),
        truncated,
        max_blockers,
    ))
}

fn p13_project_source(value: Option<&str>) -> Value {
    match value {
        Some(source) if matches!(source, "timer" | "assignment" | "on_demand" | "automation") => {
            json!(source)
        }
        Some(_) => json!("other"),
        None => Value::Null,
    }
}

fn p13_project_status(status: &str) -> &'static str {
    match status {
        "queued" => "queued",
        "claimed" => "claimed",
        "coalesced" => "coalesced",
        "skipped" => "skipped",
        "completed" => "completed",
        "failed" => "failed",
        "cancelled" => "cancelled",
        "deferred_issue_execution" => "deferred_issue_execution",
        _ => "other",
    }
}

fn p13_failure_class(status: &str) -> Value {
    // Store wakes carry no raw error text, so only the status
    // arm is reachable (upstream: failed || rawError -> failed).
    match status {
        "failed" => json!("failed"),
        "cancelled" => json!("cancelled"),
        "skipped" => json!("skipped"),
        _ => Value::Null,
    }
}

/// Map store merged wakes onto upstream wake events. Store kinds
/// `run` have no upstream counterpart and are dropped; store
/// `activity` rows surface only for the upstream wake-action
/// (`issue.tree_hold_wakeup_deferred`); wakeup rows carry no
/// reason/coalesced/claimed/finished in the store projection, so
/// those fields are null/0 (recorded divergence). Returns
/// `(wake_events ascending, activity_events ascending)` capped
/// per kind at the newest entries.
fn p13_map_wakes(
    wakes: &[Value],
    include_internal_ids: bool,
    issue_id: &str,
    max_wakes: usize,
    max_activity: usize,
) -> (Vec<Value>, Vec<Value>) {
    let mut wake_events: Vec<Value> = Vec::new();
    let mut activity_events: Vec<Value> = Vec::new();
    for wake in wakes {
        match wake.get("kind").and_then(Value::as_str) {
            Some("wakeup") => {
                let status = p13_project_status(
                    wake.get("status")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                );
                wake_events.push(json!({
                    "kind": "wake_request",
                    "agentId": if include_internal_ids { wake.get("agentId").cloned().unwrap_or(Value::Null) } else { Value::Null },
                    "source": p13_project_source(wake.get("source").and_then(Value::as_str)),
                    "reason": Value::Null,
                    "status": status,
                    "coalescedCount": 0,
                    "runId": if include_internal_ids { wake.get("runId").cloned().unwrap_or(Value::Null) } else { Value::Null },
                    "requestedAt": wake.get("createdAt").cloned().unwrap_or(Value::Null),
                    "claimedAt": Value::Null,
                    "finishedAt": Value::Null,
                    "failureClass": p13_failure_class(status),
                }));
            }
            Some("activity")
                if wake.get("action").and_then(Value::as_str)
                    == Some("issue.tree_hold_wakeup_deferred") =>
            {
                let details = &wake["details"];
                activity_events.push(json!({
                    "kind": "activity",
                    "action": "issue.tree_hold_wakeup_deferred",
                    "entityType": "issue",
                    "agentId": if include_internal_ids { details["agentId"].clone() } else { Value::Null },
                    "runId": Value::Null,
                    "createdAt": wake.get("createdAt").cloned().unwrap_or(Value::Null),
                    "source": details["source"],
                    "requestedReason": details["requestedReason"],
                    "previousReason": details["previousReason"],
                    "rootIssueId": if include_internal_ids { details["rootIssueId"].as_str().unwrap_or(issue_id) } else { issue_id },
                    "holdId": if include_internal_ids { details["holdId"].clone() } else { Value::Null },
                    "summary": "Wake was deferred because an active issue-tree hold was present.",
                }));
            }
            _ => {}
        }
    }
    let cap = |events: Vec<Value>, max: usize| -> Vec<Value> {
        if events.len() > max {
            events[events.len() - max..].to_vec()
        } else {
            events
        }
    };
    (
        cap(wake_events, max_wakes.max(1)),
        cap(activity_events, max_activity.max(1)),
    )
}

fn p13_event_ts(event: &Value) -> &str {
    if event.get("kind").and_then(Value::as_str) == Some("wake_request") {
        event
            .get("requestedAt")
            .and_then(Value::as_str)
            .unwrap_or_default()
    } else {
        event
            .get("createdAt")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }
}

/// Wake diagnosis text (upstream `buildIssueWakeDiagnosis`).
#[allow(clippy::too_many_arguments)]
fn p13_wake_diagnosis(
    issue: &Value,
    events: &[Value],
    blocker_response: &Value,
    truncated: bool,
    max_wakes: usize,
    max_activity: usize,
    lookback_days: i64,
) -> Option<String> {
    let label = p13_label(issue);
    if truncated {
        return Some(format!(
            "Wake diagnostics for {label} are truncated to {max_wakes} wake requests and {max_activity} activity records over {lookback_days} days, so the diagnosis only covers returned records."
        ));
    }
    let latest = events.first();
    if let Some(first) = latest
        && first.get("kind").and_then(Value::as_str) == Some("activity")
        && first.get("action").and_then(Value::as_str) == Some("issue.tree_hold_wakeup_deferred")
    {
        return Some(format!(
            "The most recent wake-related activity for {label} was deferred by an active issue-tree hold."
        ));
    }
    if let Some(first) = latest
        && first.get("kind").and_then(Value::as_str) == Some("wake_request")
    {
        let status = first
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let phrase = match first.get("reason").and_then(Value::as_str) {
            Some(reason) if !reason.is_empty() => format!(" for {reason}"),
            _ => String::new(),
        };
        return Some(match status {
            "deferred_issue_execution" => {
                format!("The most recent wake for {label} is deferred{phrase}.")
            }
            "failed" => format!(
                "The most recent wake for {label} failed{phrase}; raw error text is withheld."
            ),
            "skipped" | "cancelled" | "coalesced" => {
                let coalesced = first
                    .get("coalescedCount")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let extra = if coalesced > 0 {
                    format!(" and coalesced {coalesced} additional request(s)")
                } else {
                    String::new()
                };
                format!("The most recent wake for {label} was {status}{phrase}{extra}.")
            }
            "queued" | "claimed" => {
                format!("The most recent wake for {label} is currently {status}{phrase}.")
            }
            "completed" => format!("The most recent wake for {label} completed{phrase}."),
            _ => return None,
        });
    }
    if !events.is_empty() {
        return None;
    }
    if blocker_response.get("truncated").and_then(Value::as_bool) == Some(true) {
        return Some(format!(
            "No wake rows are visible for {label} in the bounded window, and blocker diagnostics are truncated, so no wake cause is inferred."
        ));
    }
    if blocker_response
        .get("omittedUnauthorizedBlockerCount")
        .and_then(Value::as_u64)
        .is_some_and(|count| count > 0)
    {
        return Some(format!(
            "No wake rows are visible for {label} in the bounded window, and one or more blockers are outside this actor's authorization boundary."
        ));
    }
    let blockers = blocker_response
        .get("blockers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if issue.get("status").and_then(Value::as_str) != Some("blocked") || blockers.is_empty() {
        return None;
    }
    if let Some(cancelled) = blockers
        .iter()
        .find(|b| b.get("status").and_then(Value::as_str) == Some("cancelled"))
    {
        return Some(format!(
            "No wake row exists for {label} in the bounded window. {label} is blocked by {}, which is cancelled; cancelled blockers do not fire issue_blockers_resolved.",
            p13_label(cancelled)
        ));
    }
    if let Some(unresolved) = blockers
        .iter()
        .find(|b| b.get("isUnresolved").and_then(Value::as_bool) == Some(true))
    {
        let status = unresolved
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        return Some(format!(
            "No wake row exists for {label} in the bounded window. {label} is blocked by {}, which is {status}, so issue_blockers_resolved has not fired.",
            p13_label(unresolved)
        ));
    }
    let ready = blocker_response
        .get("readiness")
        .and_then(|r| r.get("isDependencyReady"))
        .and_then(Value::as_bool)
        == Some(true);
    if ready {
        return Some(format!(
            "No wake row exists for {label} in the bounded window. All visible blockers are resolved, but the issue is still blocked; this is likely a stale blocker hold or an older wake outside the lookback window."
        ));
    }
    None
}

/// Wake diagnostics response for one issue (upstream
/// `buildIssueWakeDiagnosticsResponse`) composed from the store
/// merged wakes + a blocker response for the diagnosis fallback.
#[allow(clippy::too_many_arguments)]
async fn p13_wake_response_for(
    state: &AppState,
    company_id: Uuid,
    summary: &Value,
    issue_id: Uuid,
    blocker_response: &Value,
    include_internal_ids: bool,
    max_wakes: usize,
    max_activity: usize,
) -> Result<Value, ApiError> {
    let since = fmt_cost_ts(now() - time::Duration::days(P13_WAKE_LOOKBACK_DAYS));
    let raw = state
        .store
        .get_wake_diagnostics(company_id, issue_id, &since)
        .await
        .map_err(p13_store_error)?;
    let wakes = raw
        .get("wakes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let wake_total = wakes
        .iter()
        .filter(|w| w.get("kind").and_then(Value::as_str) == Some("wakeup"))
        .count();
    let activity_total = wakes
        .iter()
        .filter(|w| {
            w.get("kind").and_then(Value::as_str) == Some("activity")
                && w.get("action").and_then(Value::as_str)
                    == Some("issue.tree_hold_wakeup_deferred")
        })
        .count();
    let (wake_events, activity_events) = p13_map_wakes(
        &wakes,
        include_internal_ids,
        &issue_id.to_string(),
        max_wakes,
        max_activity,
    );
    let truncated_wakes = wake_total > max_wakes;
    let truncated_activity = activity_total > max_activity;
    let mut events: Vec<Value> = Vec::with_capacity(wake_events.len() + activity_events.len());
    events.extend(wake_events);
    events.extend(activity_events);
    events.sort_by(|a, b| p13_event_ts(b).cmp(p13_event_ts(a)));
    let truncated = truncated_wakes || truncated_activity;
    let diagnosis = p13_wake_diagnosis(
        summary,
        &events,
        blocker_response,
        truncated,
        max_wakes,
        max_activity,
        P13_WAKE_LOOKBACK_DAYS,
    );
    Ok(json!({
        "issue": summary.clone(),
        "diagnosis": diagnosis.clone(),
        "likelyReason": diagnosis,
        "events": events,
        "wakeRequestCount": wake_total.min(max_wakes),
        "activityRecordCount": activity_total.min(max_activity),
        "truncated": truncated,
        "truncatedSections": {
            "wakeRequests": truncated_wakes,
            "activityRecords": truncated_activity,
        },
        "caps": {
            "maxWakeRequests": max_wakes,
            "maxActivityRecords": max_activity,
            "lookbackDays": P13_WAKE_LOOKBACK_DAYS,
        },
    }))
}

async fn blocker_diagnostics(
    State(state): State<AppState>,
    actor: Actor,
    Path(reference): Path<String>,
) -> HandlerResult {
    let issue = load_issue_by_ref(&state, &actor, &reference).await?;
    let summary = p13_issue_summary(&issue);
    let response = p13_blocker_response_for(
        &state,
        &actor,
        issue.company_id,
        &summary,
        issue.id,
        P13_MAX_BLOCKERS,
    )
    .await?;
    Ok(json_response(StatusCode::OK, response))
}

async fn wake_diagnostics(
    State(state): State<AppState>,
    actor: Actor,
    Path(reference): Path<String>,
) -> HandlerResult {
    let issue = load_issue_by_ref(&state, &actor, &reference).await?;
    let summary = p13_issue_summary(&issue);
    let blockers = p13_blocker_response_for(
        &state,
        &actor,
        issue.company_id,
        &summary,
        issue.id,
        P13_MAX_BLOCKERS,
    )
    .await?;
    let response = p13_wake_response_for(
        &state,
        issue.company_id,
        &summary,
        issue.id,
        &blockers,
        p13_include_internal_ids(&actor),
        P13_WAKE_MAX_REQUESTS,
        P13_WAKE_MAX_ACTIVITY,
    )
    .await?;
    Ok(json_response(StatusCode::OK, response))
}

async fn subtree_diagnostics(
    State(state): State<AppState>,
    actor: Actor,
    Path(reference): Path<String>,
) -> HandlerResult {
    let issue = load_issue_by_ref(&state, &actor, &reference).await?;
    let root_summary = p13_issue_summary(&issue);
    let raw = state
        .store
        .get_subtree_diagnostics(
            issue.company_id,
            issue.id,
            P13_SUBTREE_MAX_DEPTH,
            P13_SUBTREE_MAX_NODES,
        )
        .await
        .map_err(p13_store_error)?;
    let node_rows = raw
        .get("nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let truncated_nodes = raw.get("truncated").and_then(Value::as_bool) == Some(true);
    let node_total = node_rows.len();
    let node_rows =
        retain_readable_issues(&state.store, &actor, issue.company_id, "id", node_rows).await?;
    let omitted_nodes = node_total - node_rows.len();
    let include_internal = p13_include_internal_ids(&actor);
    let visible_ids: std::collections::BTreeSet<String> = node_rows
        .iter()
        .filter_map(|n| n.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let mut nodes: Vec<Value> = Vec::with_capacity(node_rows.len());
    let mut edges: Vec<Value> = Vec::new();
    let mut any_blocker_trunc = false;
    let mut any_wake_trunc = false;
    let mut any_activity_trunc = false;
    for node in &node_rows {
        let node_id: Uuid = node
            .get("id")
            .and_then(Value::as_str)
            .and_then(|raw| Uuid::parse_str(raw).ok())
            .ok_or_else(|| ApiError::internal("subtree node id is not a uuid"))?;
        // Store subtree nodes carry no assignees; load each node
        // for the full summary shape (bounded by the 100 cap).
        let node_issue = state
            .store
            .get_issue(node_id)
            .await
            .map_err(p13_store_error)?;
        let summary = p13_issue_summary(&node_issue);
        let blocker_response = p13_blocker_response_for(
            &state,
            &actor,
            issue.company_id,
            &summary,
            node_id,
            P13_SUBTREE_MAX_BLOCKERS_PER_NODE,
        )
        .await?;
        let wake_response = p13_wake_response_for(
            &state,
            issue.company_id,
            &summary,
            node_id,
            &blocker_response,
            include_internal,
            P13_SUBTREE_MAX_WAKES_PER_NODE,
            P13_SUBTREE_MAX_ACTIVITY_PER_NODE,
        )
        .await?;
        let blockers_trunc =
            blocker_response.get("truncated").and_then(Value::as_bool) == Some(true);
        let wake_trunc = wake_response
            .get("truncatedSections")
            .and_then(|s| s.get("wakeRequests"))
            .and_then(Value::as_bool)
            == Some(true);
        let activity_trunc = wake_response
            .get("truncatedSections")
            .and_then(|s| s.get("activityRecords"))
            .and_then(Value::as_bool)
            == Some(true);
        any_blocker_trunc |= blockers_trunc;
        any_wake_trunc |= wake_trunc;
        any_activity_trunc |= activity_trunc;
        let diagnosis = wake_response
            .get("diagnosis")
            .cloned()
            .filter(|v| !v.is_null())
            .or_else(|| blocker_response.get("diagnosis").cloned());
        let parent_id = node.get("parentId").cloned().unwrap_or(Value::Null);
        let parent_visible = parent_id
            .as_str()
            .is_some_and(|parent| visible_ids.contains(parent));
        if parent_visible {
            edges.push(json!({
                "kind": "parent",
                "fromIssueId": parent_id,
                "toIssueId": node.get("id").cloned().unwrap_or(Value::Null),
                "timestamp": Value::Null,
            }));
        }
        if let Some(blockers) = blocker_response.get("blockers").and_then(Value::as_array) {
            for blocker in blockers {
                edges.push(json!({
                    "kind": "blocks",
                    "fromIssueId": blocker.get("id").cloned().unwrap_or(Value::Null),
                    "toIssueId": node.get("id").cloned().unwrap_or(Value::Null),
                    "timestamp": Value::Null,
                }));
            }
        }
        if let Some(events) = wake_response.get("events").and_then(Value::as_array) {
            for event in events {
                if event.get("kind").and_then(Value::as_str) == Some("wake_request") {
                    edges.push(json!({
                        "kind": "wake_request",
                        "issueId": node.get("id").cloned().unwrap_or(Value::Null),
                        "agentId": event.get("agentId").cloned().unwrap_or(Value::Null),
                        "reason": event.get("reason").cloned().unwrap_or(Value::Null),
                        "status": event.get("status").cloned().unwrap_or(Value::Null),
                        "timestamp": event.get("requestedAt").cloned().unwrap_or(Value::Null),
                    }));
                } else {
                    edges.push(json!({
                        "kind": "activity",
                        "issueId": node.get("id").cloned().unwrap_or(Value::Null),
                        "action": event.get("action").cloned().unwrap_or(Value::Null),
                        "timestamp": event.get("createdAt").cloned().unwrap_or(Value::Null),
                    }));
                }
            }
        }
        nodes.push(json!({
            "issue": summary,
            "parentId": if parent_visible { parent_id } else { Value::Null },
            "depth": node.get("depth").cloned().unwrap_or(Value::Null),
            "diagnosis": diagnosis.clone(),
            "likelyReason": diagnosis,
            "blockers": blocker_response.get("blockers").cloned().unwrap_or(json!([])),
            "blockerReadiness": blocker_response.get("readiness").cloned().unwrap_or(Value::Null),
            "omittedUnauthorizedBlockerCount": blocker_response.get("omittedUnauthorizedBlockerCount").cloned().unwrap_or(Value::Null),
            "wakeEvents": wake_response.get("events").cloned().unwrap_or(json!([])),
            "wakeRequestCount": wake_response.get("wakeRequestCount").cloned().unwrap_or(json!(0)),
            "activityRecordCount": wake_response.get("activityRecordCount").cloned().unwrap_or(json!(0)),
            "truncated": blockers_trunc || wake_trunc || activity_trunc,
            "truncatedSections": {
                "blockers": blockers_trunc,
                "wakeRequests": wake_trunc,
                "activityRecords": activity_trunc,
            },
        }));
    }
    // Upstream sorts edges by timestamp desc (nulls first at 0);
    // a stable sort keeps parent/block insertion order within a
    // timestamp bucket.
    let edge_ts = |edge: &Value| {
        edge.get("timestamp")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    edges.sort_by_key(|edge| std::cmp::Reverse(edge_ts(edge)));
    let truncated_sections = json!({
        "nodes": truncated_nodes,
        "depth": false,
        "blockers": any_blocker_trunc,
        "wakeRequests": any_wake_trunc,
        "activityRecords": any_activity_trunc,
    });
    let truncated = truncated_nodes || any_blocker_trunc || any_wake_trunc || any_activity_trunc;
    let diagnosis = if truncated {
        Some(format!(
            "Subtree diagnostics for {} are bounded to depth {P13_SUBTREE_MAX_DEPTH} and {P13_SUBTREE_MAX_NODES} nodes, so the diagnosis only covers returned visible nodes.",
            p13_label(&root_summary)
        ))
    } else if omitted_nodes > 0 {
        Some(format!(
            "One or more subtree nodes under {} are outside this actor's authorization boundary, so this diagnosis only covers visible nodes.",
            p13_label(&root_summary)
        ))
    } else {
        nodes
            .iter()
            .filter(|n| {
                n.get("issue")
                    .and_then(|i| i.get("status"))
                    .and_then(Value::as_str)
                    == Some("blocked")
                    && !n.get("diagnosis").is_none_or(Value::is_null)
            })
            .chain(nodes.iter().filter(|n| {
                n.get("issue")
                    .and_then(|i| i.get("status"))
                    .and_then(Value::as_str)
                    != Some("blocked")
                    && !n.get("diagnosis").is_none_or(Value::is_null)
            }))
            .next()
            .map(|node| {
                format!(
                    "{} appears to be the subtree stall point: {}",
                    p13_label(&node["issue"]),
                    node["diagnosis"].as_str().unwrap_or_default()
                )
            })
    };
    Ok(json_response(
        StatusCode::OK,
        json!({
            "issue": root_summary,
            "diagnosis": diagnosis.clone(),
            "likelyReason": diagnosis,
            "nodes": nodes,
            "edges": edges,
            "nodeCount": node_rows.len(),
            "omittedUnauthorizedNodeCount": if truncated_nodes { Value::Null } else { json!(omitted_nodes) },
            "truncated": truncated,
            "truncatedSections": truncated_sections,
            "caps": {
                "maxDepth": P13_SUBTREE_MAX_DEPTH,
                "maxNodes": P13_SUBTREE_MAX_NODES,
                "maxBlockersPerNode": P13_SUBTREE_MAX_BLOCKERS_PER_NODE,
                "maxWakeRequestsPerNode": P13_SUBTREE_MAX_WAKES_PER_NODE,
                "maxActivityRecordsPerNode": P13_SUBTREE_MAX_ACTIVITY_PER_NODE,
                "lookbackDays": P13_WAKE_LOOKBACK_DAYS,
            },
        }),
    ))
}

fn p13_actor_fallback_name(actor_type: &str, actor_id: &str) -> &'static str {
    match actor_type {
        "user" if actor_id == "local-board" => "Board",
        "user" => "A board member",
        "agent" => "An agent",
        "plugin" => "A plugin",
        _ => "Paperclip",
    }
}

/// Upstream `withActorNames`: agent/user display names with the
/// fallback ladder. Rows gain `companyId` (upstream DB rows carry
/// it; the details projection omits it).
async fn p13_with_actor_names(
    state: &AppState,
    issue: &Issue,
    rows: Vec<Value>,
) -> Result<Vec<Value>, ApiError> {
    let mut cache: HashMap<String, String> = HashMap::new();
    let mut out = Vec::with_capacity(rows.len());
    for mut row in rows {
        let actor_type = row
            .get("actorType")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let actor_id = row
            .get("actorId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let cache_key = format!("{actor_type}:{actor_id}");
        let name = match cache.get(&cache_key) {
            Some(cached) => cached.clone(),
            None => {
                let resolved = match actor_type.as_str() {
                    "agent" => match Uuid::parse_str(&actor_id) {
                        Ok(agent_id) => match state.store.get_agent(agent_id).await {
                            Ok(agent) if agent.company_id == issue.company_id => Some(agent.name),
                            _ => None,
                        },
                        Err(_) => None,
                    },
                    "user" if actor_id != "local-board" => match Uuid::parse_str(&actor_id) {
                        Ok(user_id) => match state.store.get_user(user_id).await {
                            Ok(user) => {
                                let trimmed = user.name.trim();
                                if trimmed.is_empty() {
                                    None
                                } else {
                                    Some(trimmed.to_owned())
                                }
                            }
                            Err(_) => None,
                        },
                        Err(_) => None,
                    },
                    _ => None,
                };
                let name = resolved
                    .unwrap_or_else(|| p13_actor_fallback_name(&actor_type, &actor_id).to_owned());
                cache.insert(cache_key, name.clone());
                name
            }
        };
        if let Some(map) = row.as_object_mut() {
            map.insert("companyId".to_owned(), json!(issue.company_id));
            map.insert("actorName".to_owned(), json!(name));
        }
        out.push(row);
    }
    Ok(out)
}

fn p13_parse_uuid_list(raw: &str, field: &str) -> Result<Vec<Uuid>, Response> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        match Uuid::parse_str(trimmed) {
            Ok(id) => out.push(id),
            Err(_) => {
                return Err(p13_bad_request(format!(
                    "{field} must contain 1 to 100 UUIDs"
                )));
            }
        }
    }
    Ok(out)
}

/// Comment-input facts selection (W2-08 step 1): earliest
/// activity per (commentId, action) for the given ids.
/// Empty ids return [] without touching the store.
pub(crate) async fn read_issue_comment_input_facts(
    state: &AppState,
    issue: &Issue,
    ids: &[Uuid],
) -> Result<Vec<Value>, ApiError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let facts = state
        .store
        .input_facts_for_issue(issue.company_id, issue.id, ids)
        .await
        .map_err(p13_store_error)?;
    let activity = facts
        .get("activity")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let wanted: std::collections::BTreeSet<String> = ids.iter().map(Uuid::to_string).collect();
    // Upstream `inputFactsForIssue`: actions
    // queued_comment_steered/comment_added, details.commentId
    // in the requested set, duplicate != true, distinct on
    // (commentId, action) keeping the earliest row.
    let mut picked: std::collections::BTreeMap<(String, String), Value> =
        std::collections::BTreeMap::new();
    for row in activity {
        let action = row
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if action != "issue.queued_comment_steered" && action != "issue.comment_added" {
            continue;
        }
        let details = row.get("details").cloned().unwrap_or(Value::Null);
        let comment_id = details
            .get("commentId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if !wanted.contains(&comment_id) {
            continue;
        }
        let duplicate = details.get("duplicate").cloned().unwrap_or(Value::Null);
        if duplicate == json!(true) || duplicate == json!("true") {
            continue;
        }
        let key = (comment_id, action.to_owned());
        let created = row
            .get("createdAt")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let replace = match picked.get(&key) {
            None => true,
            Some(existing) => {
                let existing_created = existing
                    .get("createdAt")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                created.as_str() < existing_created
                    || (created == existing_created
                        && row.get("id").and_then(Value::as_str).unwrap_or_default()
                            < existing
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default())
            }
        };
        if replace {
            picked.insert(key, row);
        }
    }
    let mut rows: Vec<Value> = picked.into_values().collect();
    rows.sort_by(|a, b| {
        let ka = (
            a.get("details")
                .and_then(|d| d.get("commentId"))
                .and_then(Value::as_str)
                .unwrap_or_default(),
            a.get("action").and_then(Value::as_str).unwrap_or_default(),
            a.get("createdAt")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            a.get("id").and_then(Value::as_str).unwrap_or_default(),
        );
        let kb = (
            b.get("details")
                .and_then(|d| d.get("commentId"))
                .and_then(Value::as_str)
                .unwrap_or_default(),
            b.get("action").and_then(Value::as_str).unwrap_or_default(),
            b.get("createdAt")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            b.get("id").and_then(Value::as_str).unwrap_or_default(),
        );
        ka.cmp(&kb)
    });
    Ok(rows)
}

/// Latest issue activity rows with tree-reference
/// filtering and actor names (W2-08 step 1).
pub(crate) async fn read_issue_recent_activity(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    limit: i64,
) -> Result<Vec<Value>, ApiError> {
    let mut rows = state
        .store
        .list_issue_activity(issue.company_id, issue.id, limit)
        .await
        .map_err(p13_store_error)?;
    blank_hidden_runs(&state.store, actor, issue.company_id, &mut rows, "runId").await?;
    let board = crate::routes_tree_control::tree_board_actor(actor);
    let tree_details = rows
        .iter_mut()
        .filter_map(|row| {
            let action = row.get("action")?.as_str()?;
            if !action.starts_with("issue.tree_") {
                return None;
            }
            row.get_mut("details")?.as_object_mut()
        })
        .collect();
    crate::routes_tree_control::filter_tree_references(
        state,
        issue.company_id,
        board.as_ref(),
        tree_details,
        Default::default(),
    )
    .await?;
    redact_entry_places(state, actor, issue.company_id, &mut rows).await?;
    p13_with_actor_names(state, issue, rows).await
}

async fn issue_activity(
    State(state): State<AppState>,
    actor: Actor,
    Path(reference): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let issue = load_issue_by_ref(&state, &actor, &reference).await?;
    if query.get("view").map(String::as_str) == Some("comment-inputs") {
        let raw_ids: Vec<Uuid> = match query.get("commentIds") {
            Some(raw) if !raw.trim().is_empty() => {
                let parsed = match p13_parse_uuid_list(raw, "commentIds") {
                    Ok(parsed) => parsed,
                    Err(response) => return Ok(response),
                };
                if parsed.len() > 100 {
                    return Ok(p13_bad_request("commentIds must contain at most 100 UUIDs"));
                }
                parsed
            }
            _ => Vec::new(),
        };
        if raw_ids.is_empty() {
            return Ok(json_response(StatusCode::OK, json!([])));
        }
        let rows = read_issue_comment_input_facts(&state, &issue, &raw_ids).await?;
        return Ok(json_response(StatusCode::OK, Value::Array(rows)));
    }
    // Upstream default view is unbounded; the store pins a cap
    // (recorded divergence: 1000-row ceiling, recent = 50).
    let limit: i64 = if query.get("view").map(String::as_str) == Some("recent") {
        50
    } else {
        1000
    };
    let rows = read_issue_recent_activity(&state, &actor, &issue, limit).await?;
    Ok(json_response(StatusCode::OK, Value::Array(rows)))
}

async fn issue_runs(
    State(state): State<AppState>,
    actor: Actor,
    Path(reference): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let issue = load_issue_by_ref(&state, &actor, &reference).await?;
    // Store projection is the narrow runs union (recorded
    // divergence: upstream carries work-preview/liveness fields
    // with no Rust substrate; no liveness-backfill write here).
    let (limit, selected): (i64, Vec<Uuid>) = match query.get("runIds") {
        Some(raw) => {
            if raw.trim().is_empty() {
                return Ok(p13_bad_request("runIds must contain 1 to 100 UUIDs"));
            }
            let parsed = match p13_parse_uuid_list(raw, "runIds") {
                Ok(parsed) => parsed,
                Err(response) => return Ok(response),
            };
            if parsed.is_empty() || parsed.len() > 100 {
                return Ok(p13_bad_request("runIds must contain 1 to 100 UUIDs"));
            }
            (100, parsed)
        }
        None => {
            let limit = if query.get("view").map(String::as_str) == Some("recent") {
                2
            } else {
                200
            };
            (limit, Vec::new())
        }
    };
    let scope = require_read_scope(&actor)?;
    let rows = state
        .store
        .runs_for_issue(issue.company_id, issue.id, &scope, limit, &selected)
        .await
        .map_err(p13_store_error)?;
    Ok(json_response(StatusCode::OK, Value::Array(rows)))
}

fn p13_count(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Number(number)) => number
            .as_f64()
            .filter(|parsed| parsed.is_finite() && *parsed >= 0.0),
        Some(Value::String(text)) => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|parsed| parsed.is_finite() && *parsed >= 0.0),
        _ => None,
    }
}

/// Context-usage mapping over the store latest-run projection
/// (upstream reads run-event usage items; the Rust substrate is
/// the settled run's `usageJson`/`resultJson` — recorded
/// divergence). Returns the upstream usage object or `None`
/// (route answers JSON null, upstream parity).
fn p13_context_usage_value(raw: &Value) -> Option<Value> {
    let run = raw.get("latestRun")?;
    if run.is_null() {
        return None;
    }
    let usage = run.get("usageJson").cloned().unwrap_or(Value::Null);
    let result = run.get("resultJson").cloned().unwrap_or(Value::Null);
    let context = usage
        .get("context")
        .filter(|v| v.is_object())
        .cloned()
        .or_else(|| result.get("context").filter(|v| v.is_object()).cloned())
        .unwrap_or(Value::Null);
    let used =
        p13_count(context.get("usedTokens")).or_else(|| p13_count(usage.get("usedTokens")))?;
    let window =
        p13_count(context.get("windowTokens")).or_else(|| p13_count(usage.get("windowTokens")))?;
    if window < 1.0 {
        return None;
    }
    let total = usage.get("total").cloned().unwrap_or(Value::Null);
    let input_tokens = p13_count(total.get("inputTokens"))
        .or_else(|| p13_count(usage.get("inputTokens")))
        .unwrap_or(0.0);
    let cached = p13_count(total.get("cacheReadTokens"))
        .or_else(|| p13_count(total.get("cachedInputTokens")))
        .or_else(|| p13_count(usage.get("cachedInputTokens")))
        .or_else(|| p13_count(usage.get("cacheReadTokens")))
        .unwrap_or(0.0);
    let output_tokens = p13_count(total.get("outputTokens"))
        .or_else(|| p13_count(usage.get("outputTokens")))
        .unwrap_or(0.0);
    let cost = p13_count(total.get("providerCostUsd"))
        .or_else(|| p13_count(usage.get("providerCostUsd")))
        .or_else(|| p13_count(usage.get("costUsd")));
    let snapshot = run.get("contextSnapshot").cloned().unwrap_or(Value::Null);
    let session_id = snapshot
        .get("sessionId")
        .or_else(|| snapshot.get("session_id"))
        .cloned()
        .unwrap_or(Value::Null);
    let totals = if input_tokens + output_tokens > 0.0 {
        json!({
            "inputTokens": input_tokens,
            "cachedInputTokens": cached,
            "outputTokens": output_tokens,
        })
    } else {
        Value::Null
    };
    Some(json!({
        "runId": run.get("id").cloned().unwrap_or(Value::Null),
        "agentId": run.get("agentId").cloned().unwrap_or(Value::Null),
        "sessionId": session_id,
        "usedTokens": used,
        "windowTokens": window,
        "observedAt": run.get("createdAt").cloned().unwrap_or(Value::Null),
        "totals": totals,
        "costUsd": cost.filter(|amount| *amount > 0.0).map(|amount| json!(amount)).unwrap_or(Value::Null),
        // Compaction count needs run-event substrate the store
        // projection lacks (recorded divergence).
        "compactions": 0,
    }))
}

/// Compaction availability (upstream `availability()` shape).
/// The `pending` arm needs the active run's context snapshot,
/// which the runs projection lacks (recorded divergence: an
/// active assignee run reads `agent_busy`).
/// Whether the context of a task can be summed up on request. Only the native
/// runner of the original does that, and it is not part of this server.
fn p13_compaction_availability(issue: &Issue) -> Value {
    let (code, why) = if issue.status.is_terminal() {
        ("task_closed", "Available while the task is open.")
    } else if issue.assignee_agent_id.is_none() {
        ("no_assignee", "Assign an agent to compact its context.")
    } else {
        (
            "unsupported",
            "This agent's harness can't compact on request.",
        )
    };
    json!({ "status": "unavailable", "reasonCode": code, "reason": why })
}

async fn issue_context_usage(
    State(state): State<AppState>,
    actor: Actor,
    Path(reference): Path<String>,
) -> HandlerResult {
    let issue = load_issue_by_ref(&state, &actor, &reference).await?;
    if issue.assignee_agent_id.is_none() {
        return Ok(json_response(StatusCode::OK, Value::Null));
    }
    let raw = state
        .store
        .context_usage(issue.company_id, issue.id)
        .await
        .map_err(p13_store_error)?;
    let Some(mut usage) = p13_context_usage_value(&raw) else {
        return Ok(json_response(StatusCode::OK, Value::Null));
    };
    let compaction = p13_compaction_availability(&issue);
    if let Some(map) = usage.as_object_mut() {
        map.insert("compaction".to_owned(), compaction);
    }
    Ok(json_response(StatusCode::OK, usage))
}

/// Have the agent of a task sum up what it has in mind, so that it goes on with
/// less. Only the native runner of the original can do that when asked, so that
/// this says why it cannot be done here.
async fn compact_context(
    State(state): State<AppState>,
    actor: Actor,
    Path(reference): Path<String>,
) -> HandlerResult {
    let issue = load_issue_by_ref(&state, &actor, &reference).await?;
    actor.require_board()?;
    actor.require_company(issue.company_id)?;
    if issue.conversation_agent_id.is_some()
        && issue.conversation_user_id.as_deref() != Some(board_user_id(&actor).as_str())
    {
        return Err(ApiError::forbidden(
            "Only the conversation owner can compact a chat agent's context",
        ));
    }
    let now = p13_compaction_availability(&issue);
    let said = |name: &str| now[name].as_str().unwrap_or_default();
    let (code, why) = (said("reasonCode"), said("reason"));
    let status = StatusCode::UNPROCESSABLE_ENTITY;
    Err(ApiError::detailed(status, why, code, json!({})))
}

async fn issues_for_run(
    State(state): State<AppState>,
    actor: Actor,
    Path(run_id): Path<String>,
) -> HandlerResult {
    // Oracle closure (binding): anon 401; every miss/deny
    // answers 200 [] indistinguishable.
    let empty = || json_response(StatusCode::OK, json!([]));
    let Ok(run_uuid) = Uuid::parse_str(&run_id) else {
        return Ok(empty());
    };
    match require_readable_run(&state.store, &actor, run_uuid).await {
        Ok(_) => {}
        Err(err @ ApiError::Unauthorized(_)) => return Err(err),
        Err(_) => return Ok(empty()),
    }
    let rows = match state.store.issues_for_run(run_uuid).await {
        Ok(rows) => rows,
        Err(_) => return Ok(empty()),
    };
    Ok(json_response(StatusCode::OK, Value::Array(rows)))
}

async fn recent_comments(
    State(state): State<AppState>,
    actor: Actor,
    Path(reference): Path<String>,
) -> HandlerResult {
    let issue = load_issue_by_ref(&state, &actor, &reference).await?;
    // Run-identity D10: the converged `issue:read` rule
    // replaces the former recent-only participant gate
    // (any-board pass, OR agent arm, no D1/active checks).
    if !issue_read_allowed(&state, &actor, &issue).await? {
        return Err(ApiError::not_found("issue not found"));
    }
    let exposure = comment_exposure(&state, &actor, &issue).await?;
    let value = read_issue_recent_comments(&state, &issue, exposure).await?;
    Ok(json_response(StatusCode::OK, value))
}

/// Recent-comments projection shared with chat
/// bootstrap (W2-08 step 1): conversation and ordinary
/// branches, cursor/has-more semantics preserved.
pub(crate) async fn read_issue_recent_comments(
    state: &AppState,
    issue: &Issue,
    exposure: crate::services::trust_preset::Exposure,
) -> Result<Value, ApiError> {
    if issue.conversation_agent_id.is_some() {
        let fetched = state
            .store
            .list_comments_window(issue.company_id, issue.id, true, 21, false)
            .await
            .map_err(p13_store_error)?;
        let has_more = fetched.len() > 20;
        let comments: Vec<Value> = fetched.into_iter().take(20).collect();
        let latest_comment_id = comments
            .first()
            .and_then(|c| c.get("id").cloned())
            .unwrap_or(Value::Null);
        let oldest_comment_id = comments
            .last()
            .and_then(|c| c.get("id").cloned())
            .unwrap_or(Value::Null);
        let comments = redact_comment_values(comments, exposure);
        return Ok(json!({
                "comments": comments,
                "latestCommentId": latest_comment_id,
                "oldestCommentId": oldest_comment_id,
                "hasMore": has_more,
        }));
    }
    // Non-conversation branch (upstream `readRecentComments`):
    // recent desc 7 + latest human + first human when no
    // description; dedupe order [first, human, recent…4]. Must
    // NOT emit an `oldestCommentId` key (upstream omits it).
    let recent = state
        .store
        .list_comments_window(issue.company_id, issue.id, true, 7, false)
        .await
        .map_err(p13_store_error)?;
    let human = state
        .store
        .list_comments_window(issue.company_id, issue.id, true, 1, true)
        .await
        .map_err(p13_store_error)?;
    let first_instruction: Vec<Value> = if issue
        .description
        .as_deref()
        .unwrap_or_default()
        .trim()
        .is_empty()
    {
        state
            .store
            .list_comments_window(issue.company_id, issue.id, false, 1, true)
            .await
            .map_err(p13_store_error)?
    } else {
        Vec::new()
    };
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut comments: Vec<Value> = Vec::new();
    let mut push = |comment: Value, comments: &mut Vec<Value>| {
        let id = comment
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if seen.insert(id) {
            comments.push(comment);
        }
    };
    for comment in first_instruction {
        push(comment, &mut comments);
    }
    for comment in human {
        push(comment, &mut comments);
    }
    for comment in recent.iter().take(4).cloned() {
        push(comment, &mut comments);
    }
    let included: std::collections::BTreeSet<String> = comments
        .iter()
        .filter_map(|c| c.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let has_more = recent
        .iter()
        .skip(4)
        .filter_map(|c| c.get("id").and_then(Value::as_str))
        .any(|id| !included.contains(id));
    let latest_comment_id = recent
        .first()
        .and_then(|c| c.get("id").cloned())
        .unwrap_or(Value::Null);
    let comments = redact_comment_values(comments, exposure);
    Ok(json!({
            "comments": comments,
            "latestCommentId": latest_comment_id,
            "hasMore": has_more,
    }))
}

/// Presence board gate: agents 403, anon already 401s at load.
/// User id is the actor's own id, with the `local-board`
/// fallback ONLY for the implicit local board. Identity-less
/// non-local board actors (nil user id) answer 401 instead of
/// sharing/mutating the local-board principal's read/archive
/// state (secrets `me_owner` precedent).
pub(crate) fn p13_presence_user(actor: &Actor) -> Result<String, ApiError> {
    match actor {
        Actor::Board {
            source: crate::auth::BoardSource::LocalImplicit,
            ..
        } => Ok("local-board".to_owned()),
        Actor::Board { user_id, .. } if *user_id != Uuid::nil() => Ok(user_id.to_string()),
        Actor::Board { .. } => Err(ApiError::unauthorized(
            "User identity required for issue presence",
        )),
        Actor::Agent { .. } => Err(ApiError::forbidden("Board authentication required")),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

/// Strict `{throughCommentId?}` body (upstream
/// `markIssueReadSchema`); a present id is the deferred
/// conversation path and answers loud 422 (contract T3).
fn p13_read_body(body: Option<Value>) -> Result<(), ApiError> {
    let Some(body) = body else {
        return Ok(());
    };
    let Some(map) = body.as_object() else {
        return Err(validation("request body must be a JSON object"));
    };
    for key in map.keys() {
        if key != "throughCommentId" {
            return Err(validation(format!("unknown field {key}")));
        }
    }
    match map.get("throughCommentId") {
        None => Ok(()),
        Some(Value::String(_)) => Err(validation(
            "throughCommentId is not supported (deferred): conversation read receipts are unavailable",
        )),
        Some(_) => Err(validation("throughCommentId must be a uuid")),
    }
}

/// Strict `{userId?}` inbox-archive body (upstream
/// `inboxArchiveBodySchema`); returns the trimmed userId.
fn p13_archive_body(body: Option<Value>) -> Result<Option<String>, ApiError> {
    let Some(body) = body else {
        return Ok(None);
    };
    let Some(map) = body.as_object() else {
        return Err(validation("request body must be a JSON object"));
    };
    for key in map.keys() {
        if key != "userId" {
            return Err(validation(format!("unknown field {key}")));
        }
    }
    match map.get("userId") {
        None => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Err(validation("userId must not be empty"));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(validation("userId must be a string")),
    }
}

async fn mark_issue_read(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let issue = load_issue(&state, &actor, id).await?;
    let user_id = p13_presence_user(&actor)?;
    p13_read_body(body.map(|Json(value)| value))?;
    let stamp = fmt_cost_ts(now());
    let row = state
        .store
        .mark_read(issue.company_id, issue.id, &user_id, &stamp)
        .await
        .map_err(p13_store_error)?;
    Ok(json_response(StatusCode::OK, row))
}

async fn mark_issue_unread(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let issue = load_issue(&state, &actor, id).await?;
    let user_id = p13_presence_user(&actor)?;
    let removed = state
        .store
        .mark_unread(issue.company_id, issue.id, &user_id)
        .await
        .map_err(p13_store_error)?;
    Ok(json_response(
        StatusCode::OK,
        json!({ "id": issue.id, "removed": removed.is_some() }),
    ))
}

async fn archive_issue_inbox(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let issue = load_issue(&state, &actor, id).await?;
    // A person always acts on their own inbox, whomever they name.
    let named = p13_archive_body(body.map(|Json(value)| value))?;
    let (user_id, by) = inbox_target(&state, &actor, &issue, named).await?;
    let row = state
        .store
        .archive_inbox(issue.company_id, issue.id, &user_id, &by)
        .await
        .map_err(p13_store_error)?;
    Ok(json_response(StatusCode::OK, row))
}

async fn unarchive_issue_inbox(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let issue = load_issue(&state, &actor, id).await?;
    let named = p13_archive_body(body.map(|Json(value)| value))?;
    let (user_id, by) = inbox_target(&state, &actor, &issue, named).await?;
    let removed = state
        .store
        .unarchive_inbox(issue.company_id, issue.id, &user_id, &by)
        .await
        .map_err(p13_store_error)?;
    let response = removed.unwrap_or_else(|| json!({ "ok": true, "userId": user_id }));
    Ok(json_response(StatusCode::OK, response))
}

#[cfg(test)]
mod budget_range_tests {
    use super::*;

    fn query(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn date_only_bounds_normalize_to_day_edges() {
        let (from, to) = parse_cost_range(&query(&[("from", "2026-01-05"), ("to", "2026-01-07")]))
            .expect("range parses");
        assert_eq!(from.as_deref(), Some("2026-01-05T00:00:00.000Z"));
        assert_eq!(to.as_deref(), Some("2026-01-07T23:59:59.999Z"));
    }

    #[test]
    fn all_period_forbids_bounds_and_bad_values_fail() {
        let err = parse_cost_range(&query(&[("period", "all"), ("from", "2026-01-01")]))
            .expect_err("all+from refused");
        assert!(err.to_string().contains("all-time"), "{err}");
        assert!(parse_cost_range(&query(&[("period", "week")])).is_err());
        assert!(parse_cost_range(&query(&[("from", "not-a-date")])).is_err());
        assert!(
            parse_cost_range(&query(&[("from", "2026-02-01"), ("to", "2026-01-01")])).is_err(),
            "from after to refused"
        );
    }

    #[test]
    fn limit_defaults_and_bounds() {
        assert_eq!(parse_cost_limit(&query(&[])).expect("default"), 100);
        assert_eq!(
            parse_cost_limit(&query(&[("limit", "500")])).expect("max"),
            500
        );
        assert!(parse_cost_limit(&query(&[("limit", "0")])).is_err());
        assert!(parse_cost_limit(&query(&[("limit", "501")])).is_err());
        assert!(parse_cost_limit(&query(&[("limit", "abc")])).is_err());
    }
}

#[cfg(test)]
mod issue_visibility_tests {
    use super::*;
    use crate::auth::BoardSource;

    #[tokio::test]
    async fn hidden_issue_reference_and_missing_reference_have_the_same_response() {
        let store = paperclip_db::Store::connect_memory().await.unwrap();
        let company = store
            .create_company("Reference fixture", "PAP")
            .await
            .unwrap();
        let issue = store
            .create_issue(
                company.id,
                paperclip_db::NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: "Reference fixture".to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: None,
                    assignee_user_id: None,
                    blocked_by_issue_ids: Vec::new(),
                },
            )
            .await
            .unwrap();
        let state = AppState::new(store, crate::config::Config::from_getter(|_| None).unwrap());
        let actor = Actor::Board {
            user_id: Uuid::new_v4(),
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        };
        for reference in [issue.identifier.as_deref().unwrap(), "PAP-999"] {
            let response = load_issue_by_ref(&state, &actor, reference)
                .await
                .unwrap_err()
                .into_response();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let bytes = axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap();
            assert_eq!(bytes, r#"{"error":"resource not found"}"#);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::routes_program_identity::tests::plain;
    use crate::routes_summary_slots::tests::{World, status_of};
    use crate::services::task_unblocking::tests::blocked;

    impl World {
        /// A task as a person sends it, and what they get back.
        pub(crate) async fn files_task(&self, by: &Actor, mut body: Value) -> Uuid {
            let company = Path(self.company.to_string());
            // As the page sends it.
            body["allowDuplicate"] = json!(true);
            let body = Json(serde_json::from_value(body).unwrap());
            let made = create_issue(State(self.state.clone()), by.clone(), company, body).await;
            let made = made.unwrap().into_body();
            let made = axum::body::to_bytes(made, usize::MAX).await.unwrap();
            let made: Value = serde_json::from_slice(&made).unwrap();
            made["id"].as_str().unwrap().parse().unwrap()
        }

        pub(crate) async fn alters(&self, by: &Actor, task: Uuid, body: Value) {
            self.tries(by, task, body).await.unwrap();
        }

        pub(crate) async fn tries(&self, by: &Actor, task: Uuid, body: Value) -> HandlerResult {
            let (state, task) = (State(self.state.clone()), Path(task.to_string()));
            patch_issue(state, plain(by), task, Json(body)).await
        }

        /// What was said on a task, the oldest first.
        async fn words(&self, task: Uuid) -> Vec<String> {
            let said = self.state.store.list_comments(task).await.unwrap();
            let body = |one: &Value| one["body"].as_str().unwrap().to_owned();
            said.iter().map(body).collect()
        }

        /// One more agent of the company.
        pub(crate) async fn helper_agent(&self, name: &str) -> Uuid {
            let kind = "claude_local".parse().unwrap();
            let (role, none) = (paperclip_domain::AgentRole::General, json!({}));
            let store = &self.state.store;
            let made = store.create_agent(self.company, name, role, &kind, &none, None, false);
            made.await.unwrap().id
        }

        async fn run_status(&self, run: Uuid) -> HeartbeatRunStatus {
            self.state.store.get_run(run).await.unwrap().status
        }

        pub(crate) async fn speaks(&self, by: &Actor, task: Uuid, body: Value) -> HandlerResult {
            let (task, body) = (
                Path(task.to_string()),
                serde_json::from_value(body).unwrap(),
            );
            create_comment(State(self.state.clone()), plain(by), task, Json(body)).await
        }

        /// Why the runs that wait were asked for, for each task.
        pub(crate) async fn awaits(&self, task: Uuid) -> Vec<String> {
            let sql = "SELECT COALESCE(json_extract(context_snapshot, '$.wakeReason'), '') \
                 FROM heartbeat_runs WHERE issue_id = ? AND status = 'queued' \
                 ORDER BY created_at, id";
            sqlx::query_scalar(sql)
                .bind(task.to_string())
                .fetch_all(self.state.store.pool())
                .await
                .unwrap()
        }

        /// The agent in its next run, which works for Ann.
        pub(crate) async fn works_for_ann(&self, task: Uuid) -> Actor {
            let mut agent = self.on(task).await;
            if let Actor::Agent {
                responsible_user_id,
                ..
            } = &mut agent
            {
                *responsible_user_id = board_user_id(&self.ann);
            }
            agent
        }

        async fn status_now(&self, task: Uuid) -> IssueStatus {
            self.state.store.get_issue(task).await.unwrap().status
        }

        /// This task has to wait for that one.
        async fn holds_up(&self, first: Uuid, then: Uuid) {
            let ids = [Uuid::now_v7(), self.company, first, then].map(|id| id.to_string());
            self.run(
                "INSERT INTO issue_relations (id, company_id, issue_id, related_issue_id, type, \
                 created_at, updated_at) VALUES (?, ?, ?, ?, 'blocks', \
                 '2026-12-25T00:00:00.000Z', '2026-12-25T00:00:00.000Z')",
                &[&ids[0], &ids[1], &ids[2], &ids[3]],
            )
            .await;
        }
    }

    #[tokio::test]
    async fn no_agent_here_sums_up_its_context_when_asked() {
        let w = World::new().await;
        let task = w.task("Open", "todo", &w.ann, false).await;
        let asks = async |by: &Actor| {
            let asked = compact_context(State(w.state.clone()), by.clone(), Path(task.to_string()));
            let refused = asked.await.unwrap_err();
            let code = match &refused {
                ApiError::Detailed { code, .. } => code.clone(),
                _ => String::new(),
            };
            (refused.status().as_u16(), code)
        };
        assert_eq!(asks(&w.ann).await, (422, "no_assignee".to_owned()));
        w.run(
            "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
            &[&w.writer.to_string(), &task.to_string()],
        )
        .await;
        assert_eq!(asks(&w.ann).await, (422, "unsupported".to_owned()));
        assert_eq!(asks(&w.viewer()).await.0, 403);
    }

    #[tokio::test]
    async fn a_task_wakes_the_agent_it_is_given_to() {
        let w = World::new().await;
        let given = json!({ "title": "Fix it", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        assert_eq!(w.status_now(task).await, IssueStatus::Todo);
        assert_eq!(w.awaits(task).await, ["issue_assigned"]);
        // It will see that once it begins.
        w.alters(&w.ann, task, json!({ "priority": "high" })).await;
        w.alters(&w.ann, task, json!({ "status": "backlog" })).await;
        w.alters(&w.ann, task, json!({ "status": "todo" })).await;
        assert_eq!(w.awaits(task).await.len(), 1);

        let open = w.files_task(&w.ann, json!({ "title": "Some day" })).await;
        assert_eq!(w.status_now(open).await, IssueStatus::Backlog);
        let rests = json!({ "title": "b", "status": "backlog", "assigneeAgentId": w.writer });
        let rests = w.files_task(&w.ann, rests).await;
        assert!(w.awaits(rests).await.is_empty());
        w.alters(&w.ann, rests, json!({ "status": "todo" })).await;
        assert_eq!(w.awaits(rests).await, ["issue_status_changed"]);
        let handed = json!({ "assigneeAgentId": w.writer, "status": "todo" });
        w.alters(&w.ann, open, handed).await;
        assert_eq!(w.awaits(open).await, ["issue_assigned"]);

        let done = json!({ "title": "d", "status": "done", "assigneeAgentId": w.writer });
        let done = w.files_task(&w.ann, done).await;
        assert!(w.awaits(done).await.is_empty());
    }

    #[tokio::test]
    async fn what_is_said_on_a_task_reaches_its_agent() {
        let w = World::new().await;
        let given = json!({ "title": "Fix it", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let agent = w.works_for_ann(task).await;
        let said = |body: &str| json!({ "body": body });
        // Not what it says itself.
        w.speaks(&agent, task, said("I begin.")).await.unwrap();
        assert!(w.awaits(task).await.is_empty());
        w.speaks(&w.ann, task, said("Blue, please.")).await.unwrap();
        w.speaks(&w.ann, task, said("Or green.")).await.unwrap();
        assert_eq!(w.awaits(task).await, ["issue_commented"]);

        // The run that works on it comes first.
        let store = &w.state.store;
        assert!(store.claim_next_run(w.writer).await.unwrap().is_none());
        w.end_runs().await;
        w.run(
            "UPDATE issues SET checkout_run_id = NULL, execution_run_id = NULL, \
             execution_locked_at = NULL, status = 'in_review'",
            &[],
        )
        .await;
        // `end_runs` ended the one that waits as well.
        w.speaks(&w.ann, task, said("Not yet.")).await.unwrap();
        let run = store.claim_next_run(w.writer).await.unwrap().unwrap();
        let checked = store.checkout_issue(task, w.writer, run.id).await.unwrap();
        assert_eq!(checked.status, IssueStatus::InReview);
        let told = store.claimed_queued_comments(w.company, task, run.id).await;
        assert_eq!(told.unwrap()[0].body, "Not yet.");
    }

    #[tokio::test]
    async fn a_comment_of_a_person_ends_the_questions_that_ask_for_it() {
        let w = World::new().await;
        let given = json!({ "title": "Fix it", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let ends = json!({ "supersedeOnUserComment": true });
        let stays = json!({ "supersedeOnUserComment": false });
        let tool =
            json!({ "supersedeOnUserComment": true, "toolAction": { "actionRequestId": "x" } });
        let later = paperclip_db::fmt_time(now() + time::Duration::hours(1));
        let mut asked = Vec::new();
        for (kind, payload, at) in [
            ("request_confirmation", &ends, None),
            ("ask_user_questions", &ends, None),
            ("request_item_verdicts", &ends, None),
            ("request_confirmation", &stays, None),
            ("request_confirmation", &tool, None),
            ("request_confirmation", &ends, Some(&later)),
        ] {
            let more = json!({ "payload": payload, "at": at });
            asked.push(w.question(task, kind, more).await);
        }
        let agent = w.on(task).await;
        let said = |text: &str| json!({ "body": text });
        w.speaks(&agent, task, said("I wait.")).await.unwrap();
        let mut seen = Vec::new();
        for by in [None, Some(&w.ann)] {
            if let Some(by) = by {
                w.speaks(by, task, said("Blue, please.")).await.unwrap();
            }
            for id in &asked {
                let id = id.parse().unwrap();
                let one = w.state.store.get_interaction(w.company, task, id).await;
                seen.push(one.unwrap().unwrap());
            }
        }
        let open: Vec<bool> = seen.iter().map(|one| one["status"] == "pending").collect();
        assert_eq!(open[..6], [true; 6]);
        assert_eq!(open[6..], [false, false, false, true, true, true]);
        assert_eq!(seen[6]["result"]["outcome"], "superseded_by_comment");
        assert_eq!(
            seen[7]["result"]["expirationReason"],
            "superseded_by_comment"
        );
        assert_eq!(seen[8]["result"]["complete"], false);
        assert!(seen[6]["resolvedByUserId"].is_string());
    }

    #[tokio::test]
    async fn a_task_shows_that_somebody_works_on_it() {
        let w = World::new().await;
        let store = &w.state.store;
        let first = w.files_task(&w.ann, json!({ "title": "First" })).await;
        let begins = async |status: &str, why: &str| {
            let given = json!({ "title": "Then", "assigneeAgentId": w.writer });
            let task = w.files_task(&w.ann, given).await;
            w.run(
                "UPDATE issues SET status = ? WHERE id = ?",
                &[status, &task.to_string()],
            )
            .await;
            w.run(
                "UPDATE heartbeat_runs SET context_snapshot = ? WHERE issue_id = ?",
                &[why, &task.to_string()],
            )
            .await;
            task
        };
        let assigned = r#"{"wakeReason":"issue_assigned"}"#;
        let answer = r#"{"wakeReason":"issue_commented","interactionId":"x"}"#;
        let said = r#"{"wakeReason":"issue_commented"}"#;
        let decided = r#"{"decisionId":"x","outcome":"decided"}"#;
        let too_late = r#"{"decisionId":"x","outcome":"expired"}"#;
        for (status, why, then) in [
            ("in_review", decided, IssueStatus::InProgress),
            ("in_review", too_late, IssueStatus::InReview),
            ("backlog", said, IssueStatus::InProgress),
            ("todo", assigned, IssueStatus::InProgress),
            ("blocked", said, IssueStatus::InProgress),
            ("blocked", answer, IssueStatus::Blocked),
            ("in_review", said, IssueStatus::InReview),
            ("in_review", answer, IssueStatus::InProgress),
        ] {
            let task = begins(status, why).await;
            w.on(task).await;
            assert_eq!(w.status_now(task).await, then, "{status} {why}");
            w.end_runs().await;
        }

        // What it waits for is not there yet.
        let waits = begins("todo", said).await;
        w.holds_up(first, waits).await;
        w.on(waits).await;
        assert_eq!(w.status_now(waits).await, IssueStatus::Todo);
        w.end_runs().await;

        // Somebody set it aside before the agent began.
        let aside = begins("backlog", assigned).await;
        let run = store.claim_next_run(w.writer).await.unwrap().unwrap().id;
        let taken = store.checkout_issue(aside, w.writer, run).await;
        assert!(matches!(taken, Err(StoreError::Conflict(_))));
        assert_eq!(w.status_now(aside).await, IssueStatus::Backlog);
        w.end_runs().await;

        // But not when a person said more meanwhile.
        let given = json!({ "title": "Later", "assigneeAgentId": w.writer });
        let later = w.files_task(&w.ann, given).await;
        w.alters(&w.ann, later, json!({ "status": "backlog" }))
            .await;
        let is_awaited = async || {
            let awaited = store.is_run_awaited(w.company, w.writer, later);
            awaited.await.unwrap()
        };
        assert!(!is_awaited().await);
        let said = json!({ "body": "Please start after all." });
        w.speaks(&w.ann, later, said).await.unwrap();
        assert_eq!(w.awaits(later).await.len(), 1);
        assert!(is_awaited().await);
        w.on(later).await;
        assert_eq!(w.status_now(later).await, IssueStatus::InProgress);
        w.end_runs().await;

        // Whoever lets go of it has not done it.
        let task = begins("todo", assigned).await;
        let run = run_of(&w.on(task).await);
        store.release_issue(task, run).await.unwrap();
        let now = store.get_issue(task).await.unwrap();
        assert_eq!(now.status, IssueStatus::Todo);
        assert_eq!(now.assignee_agent_id, Some(w.writer));
    }

    #[tokio::test]
    async fn a_run_checks_out_its_own_task_again() {
        let w = World::new().await;
        let given = json!({ "title": "Fix it", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let agent = w.on(task).await;
        let checks_out = async |task: Uuid, expected: Value| {
            let body = json!({ "agentId": w.writer, "expectedStatuses": expected });
            let body = Json(serde_json::from_value(body).unwrap());
            let at = Path(task.to_string());
            status_of(checkout_issue(State(w.state.clone()), agent.clone(), at, body).await)
        };
        // As the skill tells it to, though it has the task already.
        let usual = json!(["todo", "backlog", "blocked"]);
        assert_eq!(checks_out(task, usual.clone()).await, 200);
        let run = run_of(&agent);
        w.state.store.release_issue(task, run).await.unwrap();
        w.run("UPDATE issues SET status = 'in_review'", &[]).await;
        assert_eq!(checks_out(task, usual.clone()).await, 409);
        w.run("UPDATE issues SET status = 'blocked'", &[]).await;
        assert_eq!(checks_out(task, json!(["todo"])).await, 409);
        assert_eq!(checks_out(task, usual).await, 200);
        let now = w.state.store.get_issue(task).await.unwrap();
        assert_eq!(
            (now.status, now.checkout_run_id),
            (IssueStatus::InProgress, Some(run))
        );
    }

    #[tokio::test]
    async fn of_two_runs_claimed_for_one_task_the_second_waits() {
        let w = World::new().await;
        let given = json!({ "title": "Fix it", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let store = &w.state.store;
        let one = store.claim_next_run(w.writer).await.unwrap().unwrap().id;
        let said = json!({ "body": "Blue, please." });
        w.speaks(&w.ann, task, said).await.unwrap();
        let two = store.claim_next_run(w.writer).await.unwrap().unwrap().id;
        assert_ne!(one, two);
        // Nobody has the task yet.
        assert!(!store.wait_for_task(w.company, task, two).await.unwrap());
        store.checkout_issue(task, w.writer, one).await.unwrap();
        let taken = store.checkout_issue(task, w.writer, two).await;
        assert!(matches!(taken, Err(StoreError::Conflict(_))));
        assert!(!store.wait_for_task(w.company, task, one).await.unwrap());
        assert!(store.wait_for_task(w.company, task, two).await.unwrap());
        assert!(store.claim_next_run(w.writer).await.unwrap().is_none());
        let id = two.to_string();
        // Whom it speaks for is open again, as somebody can still join it.
        let decided = store.list_run_identity_contexts(w.company, &id).await;
        assert!(decided.unwrap().is_empty());
        let said = json!({ "body": "Two coats." });
        w.speaks(&w.ann, task, said).await.unwrap();

        // It is next, and still knows what was said.
        w.run(
            "UPDATE heartbeat_runs SET status = 'succeeded' WHERE id = ?",
            &[&one.to_string()],
        )
        .await;
        let next = store.claim_next_run(w.writer).await.unwrap().unwrap();
        assert_eq!(next.id, two);
        let decided = store.list_run_identity_contexts(w.company, &id).await;
        // One of its own, and one for each thing that was said.
        assert_eq!(decided.unwrap().len(), 3);
        let told = store.claimed_queued_comments(w.company, task, two).await;
        let told: Vec<_> = told.unwrap().into_iter().map(|one| one.body).collect();
        assert_eq!(told, ["Blue, please.", "Two coats."]);
    }

    #[tokio::test]
    async fn an_agent_gives_work_to_others_for_the_person_it_works_for() {
        let w = World::new().await;
        let whole = json!({ "title": "Whole", "assigneeAgentId": w.writer });
        let whole = w.files_task(&w.ann, whole).await;
        let agent = w.works_for_ann(whole).await;
        let other = w.helper_agent("Bo").await;

        // A new one, and one of Ann's that nobody has.
        let part = json!({ "title": "Part", "parentId": whole, "assigneeAgentId": other });
        let part = w.files_task(&agent, part).await;
        assert_eq!(w.awaits(part).await, ["issue_assigned"]);
        let people = w.state.store.task_people(w.company, part).await.unwrap();
        assert_eq!(people.responsible, Some(board_user_id(&w.ann)));
        let hers = w.files_task(&w.ann, json!({ "title": "Hers" })).await;
        let give = json!({ "assigneeAgentId": other, "status": "todo", "comment": "For you." });
        w.alters(&agent, hers, give.clone()).await;
        assert_eq!(w.awaits(hers).await, ["issue_assigned"]);

        // Not somebody else's, whose person would answer for what it wrote.
        let bens = w.files_task(&w.ben, json!({ "title": "Ben's" })).await;
        assert_eq!(status_of(w.tries(&agent, bens, give.clone()).await), 403);
        w.alters(&agent, bens, json!({ "comment": "May I?" })).await;
        // Nor one that is being worked on.
        let run = w.state.store.claim_next_run(other).await.unwrap().unwrap();
        let task = run.issue_id.unwrap();
        let store = &w.state.store;
        store.checkout_issue(task, other, run.id).await.unwrap();
        let change = json!({ "title": "New" });
        assert_eq!(status_of(w.tries(&agent, task, change.clone()).await), 409);
        // Once that has ended it can be, also when the task still says so.
        store.cancel_run(run.id).await.unwrap();
        w.run(
            "UPDATE issues SET status = 'in_progress' WHERE id = ?",
            &[&task.to_string()],
        )
        .await;
        w.alters(&agent, task, change).await;

        // Its own goes back to who wanted it, or to a member of the company.
        let nobody = json!({ "assigneeUserId": Uuid::now_v7() });
        assert_eq!(status_of(w.tries(&agent, whole, nobody).await), 422);
        let gone = json!({ "assigneeAgentId": Uuid::now_v7() });
        assert_eq!(status_of(w.tries(&w.ann, whole, gone).await), 422);
        let back = json!({ "assigneeUserId": board_user_id(&w.ann), "status": "in_review" });
        w.alters(&agent, whole, back).await;
    }

    #[tokio::test]
    async fn a_private_task_and_one_without_trust_stay_where_they_are() {
        let w = World::new().await;
        let secret = json!({
            "title": "Secret", "visibility": "private", "assigneeAgentId": w.writer,
        });
        let secret = w.files_task(&w.ann, secret).await;
        let agent = w.works_for_ann(secret).await;
        let other = w.helper_agent("Bo").await;
        let give = json!({ "assigneeAgentId": other });
        assert_eq!(status_of(w.tries(&agent, secret, give).await), 403);
        let hers = w.files_task(&w.ann, json!({ "title": "Hers" })).await;
        w.distrust().await;
        w.run(
            "UPDATE agents SET permissions = ?",
            &[&json!({ "authorizationPolicy": {
                "trustPreset": "low_trust_review",
                "trustBoundary": { "companyId": w.company, "issueIds": [secret, hers] },
            } })
            .to_string()],
        )
        .await;
        let change = json!({ "title": "New" });
        assert_eq!(status_of(w.tries(&agent, hers, change).await), 403);
    }

    #[tokio::test]
    async fn a_run_changes_only_so_many_other_tasks() {
        let w = World::new().await;
        let whole = json!({ "title": "Whole", "assigneeAgentId": w.writer });
        let whole = w.files_task(&w.ann, whole).await;
        let agent = w.works_for_ann(whole).await;
        let hers = w.files_task(&w.ann, json!({ "title": "Hers" })).await;
        let own = w.files_task(&agent, json!({ "title": "Its own" })).await;
        for at in 0..20 {
            let said = json!({ "comment": format!("Word {at}.") });
            w.alters(&agent, hers, said.clone()).await;
            // Its task and what it made itself do not count.
            w.alters(&agent, whole, said).await;
            let change = json!({ "description": format!("{at}") });
            w.alters(&agent, own, change).await;
        }
        // Nor does it help to say that it made this one.
        let made = json!({ "action": "issue.created", "entityType": "issue", "entityId": hers });
        let made = Json(serde_json::from_value(made).unwrap());
        let company = Path(w.company.to_string());
        let filed = create_activity(State(w.state.clone()), agent.clone(), company, made).await;
        assert_eq!(status_of(filed), 200);
        let more = json!({ "comment": "And more." });
        assert_eq!(status_of(w.tries(&agent, hers, more.clone()).await), 429);
        w.alters(&agent, whole, more).await;
    }

    #[tokio::test]
    async fn an_agent_gives_away_only_what_its_person_wants() {
        let w = World::new().await;
        let bens = json!({ "title": "Ben's", "assigneeAgentId": w.writer });
        let bens = w.files_task(&w.ben, bens).await;
        let agent = w.works_for_ann(bens).await;
        let other = w.helper_agent("Bo").await;
        let give = json!({ "assigneeAgentId": other });
        // It works there for Ann now, but Bo would do so for Ben.
        assert_eq!(status_of(w.tries(&agent, bens, give.clone()).await), 403);

        // Whoever works for nobody could have others work for somebody.
        let open = w.files_task(&w.ann, json!({ "title": "Open" })).await;
        w.run(
            "UPDATE issues SET responsible_user_id = NULL WHERE id = ?",
            &[&open.to_string()],
        )
        .await;
        let works_for = |person: &str| {
            let mut agent = agent.clone();
            if let Actor::Agent {
                responsible_user_id,
                ..
            } = &mut agent
            {
                *responsible_user_id = person.to_owned();
            }
            agent
        };
        let files = |by: Actor, to: Uuid| {
            let new = json!({ "title": "New", "parentId": bens, "assigneeAgentId": to });
            let new = serde_json::from_value(new).unwrap();
            let state = w.state.clone();
            let company = w.company;
            async move { create_issue_inner(&state, &by, company, None, new).await }
        };
        for person in ["unknown", "local-board", crate::auth::EVERYBODY] {
            let agent = works_for(person);
            assert_eq!(
                status_of(files(agent.clone(), other).await),
                403,
                "{person}"
            );
            let change = json!({ "title": "New" });
            assert_eq!(
                status_of(w.tries(&agent, open, change).await),
                403,
                "{person}"
            );
        }
        let everybody = works_for(crate::auth::EVERYBODY);
        assert_eq!(status_of(files(everybody, w.writer).await), 403);

        // With nobody there at all, that is how the operator has it.
        w.run("DELETE FROM company_memberships", &[]).await;
        w.run(
            "UPDATE issues SET responsible_user_id = NULL, created_by_user_id = NULL",
            &[],
        )
        .await;
        w.run("UPDATE heartbeat_runs SET responsible_user_id = NULL", &[])
            .await;
        let nobody = works_for("unknown");
        assert_eq!(status_of(files(nobody.clone(), other).await), 200);
        w.alters(&nobody, open, give).await;
    }

    #[tokio::test]
    async fn an_agent_without_a_run_does_only_so_much_in_an_hour() {
        let w = World::new().await;
        let mine = json!({ "title": "Mine", "assigneeAgentId": w.writer });
        let mine = w.files_task(&w.ann, mine).await;
        let mut agent = w.works_for_ann(mine).await;
        if let Actor::Agent { run_id, .. } = &mut agent {
            *run_id = None;
        }
        let hers = w.files_task(&w.ann, json!({ "title": "Hers" })).await;
        for at in 0..20 {
            let said = json!({ "comment": format!("Word {at}.") });
            w.alters(&agent, hers, said.clone()).await;
            w.alters(&agent, mine, said).await;
        }
        let more = json!({ "comment": "And more." });
        assert_eq!(status_of(w.tries(&agent, hers, more.clone()).await), 429);
        w.alters(&agent, mine, more).await;
    }

    #[tokio::test]
    async fn agents_hand_work_on_only_so_many_times() {
        let w = World::new().await;
        let first = json!({ "title": "First", "assigneeAgentId": w.writer });
        let first = w.files_task(&w.ann, first).await;
        let agent = w.works_for_ann(first).await;
        let other = w.helper_agent("Bo").await;
        let run = run_of(&agent);
        let new = json!({ "title": "Next", "assigneeAgentId": other });
        let next = w.files_task(&agent, new.clone()).await;
        let store = &w.state.store;
        assert_eq!(store.handed_on(w.company, run, 10).await.unwrap(), 0);
        // Whoever has that one works for somebody who got it from an agent.
        w.run(
            "UPDATE heartbeat_runs SET issue_id = ? WHERE id = ?",
            &[&next.to_string(), &run.to_string()],
        )
        .await;
        assert_eq!(store.handed_on(w.company, run, 10).await.unwrap(), 10);
        // A post for somebody can become a task later, so it counts as one.
        let sql = "UPDATE activity_log SET action = 'channel.post_created' \
                   WHERE entity_id = ? AND action = 'issue.created'";
        w.run(sql, &[&next.to_string()]).await;
        assert_eq!(store.handed_on(w.company, run, 10).await.unwrap(), 10);
        let made = store.reach_of(w.company, w.writer, Some(run)).await;
        assert_eq!(made.unwrap().created, 1);
        let new = || serde_json::from_value(new.clone()).unwrap();
        let more = create_issue_inner(&w.state, &agent, w.company, None, new()).await;
        assert_eq!(status_of(more), 429);
        // A person who says something there wants it to go on.
        w.speaks(&w.ann, next, json!({ "body": "Good." }))
            .await
            .unwrap();
        assert_eq!(store.handed_on(w.company, run, 10).await.unwrap(), 0);
        let more = create_issue_inner(&w.state, &agent, w.company, None, new()).await;
        assert_eq!(status_of(more), 200);
    }

    #[tokio::test]
    async fn agents_among_themselves_come_to_an_end() {
        let w = World::new().await;
        let mine = json!({ "title": "Mine", "assigneeAgentId": w.writer });
        let mine = w.files_task(&w.ann, mine).await;
        let agent = w.works_for_ann(mine).await;
        let other = w.helper_agent("Bo").await;
        let given = json!({ "title": "Given", "status": "backlog", "assigneeAgentId": other });
        let given = w.files_task(&w.ann, given).await;
        for _ in 0..30 {
            let ids = [Uuid::now_v7(), w.company, other, given].map(|id| id.to_string());
            w.run(
                "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, \
                 status, created_at, updated_at) VALUES (?, ?, ?, 'issue', ?, 'succeeded', \
                 '2099-01-01T00:00:00.000Z', '2099-01-01T00:00:00.000Z')",
                &[&ids[0], &ids[1], &ids[2], &ids[3]],
            )
            .await;
        }
        w.alters(&agent, given, json!({ "status": "todo" })).await;
        assert!(w.awaits(given).await.is_empty());
        let held: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log WHERE action = 'issue.wake_held_back'",
        )
        .fetch_one(w.state.store.pool())
        .await
        .unwrap();
        assert_eq!(held, 1);
        w.speaks(&w.ann, given, json!({ "body": "Go on." }))
            .await
            .unwrap();
        assert_eq!(w.awaits(given).await, ["issue_commented"]);
    }

    /// A monitor for in so many minutes, with these fields as well.
    fn looks_in(minutes: i64, more: Value) -> Value {
        let at = paperclip_domain::now() + time::Duration::minutes(minutes);
        let mut monitor = json!({ "nextCheckAt": paperclip_db::fmt_time(at) });
        for (name, value) in more.as_object().unwrap() {
            monitor[name] = value.clone();
        }
        json!({ "status": "in_progress", "executionPolicy": { "monitor": monitor } })
    }

    #[tokio::test]
    async fn an_agent_looks_again_later() {
        let w = World::new().await;
        let given = json!({ "title": "Release", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let agent = w.works_for_ann(task).await;
        let store = &w.state.store;
        let looks = looks_in(
            60,
            json!({ "notes": "Is the build green?", "externalRef": "x" }),
        );
        w.alters(&agent, task, looks).await;
        let issue = store.get_issue(task).await.unwrap();
        let shown = issue_value(&w.state, &w.ann, &issue).await.unwrap();
        assert!(shown["monitorNextCheckAt"].is_string());
        let monitor = &shown["executionPolicy"]["monitor"];
        assert_eq!(monitor["notes"], "Is the build green?");
        assert_eq!(monitor["externalRef"], "[redacted]");
        assert_eq!(monitor["scheduledBy"], "assignee");

        let later = |minutes| paperclip_domain::now() + time::Duration::minutes(minutes);
        let due = |minutes| task_monitors::check_due(&w.state, later(minutes));
        assert_eq!(due(30).await.unwrap(), 0);
        assert!(w.awaits(task).await.is_empty());
        assert_eq!(due(61).await.unwrap(), 1);
        assert_eq!(due(61).await.unwrap(), 0);
        assert_eq!(w.awaits(task).await, ["issue_monitor_due"]);
        let had = store.task_monitor(task).await.unwrap().unwrap();
        assert_eq!((had.status.as_str(), had.attempt_count), ("triggered", 1));

        // A task that is closed waits for nothing.
        w.alters(&agent, task, looks_in(60, json!({}))).await;
        w.alters(&agent, task, json!({ "status": "done" })).await;
        let had = store.task_monitor(task).await.unwrap().unwrap();
        assert_eq!(had.clear_reason.as_deref(), Some("done"));
        assert_eq!(due(61).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_monitor_is_all_an_agent_sets_of_the_policy() {
        let w = World::new().await;
        let given = json!({ "title": "Release", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given.clone()).await;
        let agent = w.works_for_ann(task).await;
        let store = &w.state.store;
        let saved = json!({ "maxReviewRounds": 2 });
        let policy = json!({ "executionPolicy": saved });
        w.alters(&w.ann, task, policy).await;
        let with = |name: &str, value: Value| {
            let mut looks = looks_in(60, json!({}));
            looks["executionPolicy"][name] = value;
            looks
        };
        for (name, value) in [
            ("maxReviewRounds", json!(3)),
            ("authorizationPolicy", json!({})),
            ("stages", json!([{ "id": "a" }])),
        ] {
            let status = status_of(w.tries(&agent, task, with(name, value)).await);
            assert_eq!(status, 403, "{name}");
        }
        w.alters(&agent, task, with("maxReviewRounds", json!(2)))
            .await;
        let clear = json!({ "executionPolicy": { "monitor": null } });
        w.alters(&agent, task, clear).await;
        assert_eq!(
            store.get_issue_execution_policy(task).await.unwrap(),
            Some(saved)
        );
        let had = store.task_monitor(task).await.unwrap().unwrap();
        assert_eq!(had.clear_reason.as_deref(), Some("manual"));

        // What is not one, or not for this task.
        let mut waits = looks_in(60, json!({}));
        waits["status"] = json!("todo");
        for wrong in [
            waits,
            looks_in(-1, json!({})),
            looks_in(60, json!({ "nextCheckAt": "9999-12-31T23:59:59-01:00" })),
            looks_in(60, json!({ "maxAttempts": 0 })),
            looks_in(60, json!({ "recoveryPolicy": "none" })),
            looks_in(60, json!({ "serviceName": "AI provider quota" })),
            json!({ "executionPolicy": { "monitor": {} } }),
        ] {
            let status = status_of(w.tries(&agent, task, wrong.clone()).await);
            assert_eq!(status, 422, "{wrong}");
        }
        let other = w.files_task(&w.ann, json!({ "title": "Other" })).await;
        let mut looks = looks_in(60, json!({}));
        looks.as_object_mut().unwrap().remove("status");
        assert_eq!(status_of(w.tries(&agent, other, looks).await), 403);

        // A run without trust has nobody else look.
        let bounded = json!({ "authorizationPolicy": {
            "trustPreset": "low_trust_review",
            "trustBoundary": { "companyId": w.company, "issueIds": [task] },
        } });
        w.run("UPDATE agents SET permissions = ?", &[&bounded.to_string()])
            .await;
        let tells = looks_in(60, json!({ "recoveryPolicy": "escalate_to_board" }));
        assert_eq!(status_of(w.tries(&agent, task, tells).await), 403);
        w.alters(&agent, task, looks_in(60, json!({}))).await;
    }

    #[tokio::test]
    async fn a_monitor_ends_at_its_limits() {
        let w = World::new().await;
        let given = json!({ "title": "Release", "assigneeAgentId": w.writer });
        let store = &w.state.store;
        let later = paperclip_domain::now() + time::Duration::minutes(90);
        for (policy, wakes) in [
            (Value::Null, true),
            (json!("escalate_to_board"), false),
            (json!("create_recovery_issue"), false),
        ] {
            let task = w.files_task(&w.ann, given.clone()).await;
            let timeout = paperclip_domain::now() + time::Duration::minutes(70);
            let timeout = paperclip_db::fmt_time(timeout);
            let looks = json!({ "timeoutAt": timeout, "recoveryPolicy": policy });
            w.alters(&w.ann, task, looks_in(60, looks)).await;
            assert_eq!(task_monitors::check_due(&w.state, later).await.unwrap(), 0);
            let had = store.task_monitor(task).await.unwrap().unwrap();
            assert_eq!(had.clear_reason.as_deref(), Some("timeout_exceeded"));
            let woken = w
                .awaits(task)
                .await
                .contains(&"issue_monitor_recovery".to_owned());
            assert_eq!(woken, wakes, "{policy}");
            let told = w.words(task).await.len();
            assert_eq!(told, usize::from(policy == "escalate_to_board"), "{policy}");
            let parts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM issues WHERE parent_id = ?")
                .bind(task.to_string())
                .fetch_one(store.pool())
                .await
                .unwrap();
            assert_eq!(
                parts,
                i64::from(policy == "create_recovery_issue"),
                "{policy}"
            );
        }
    }

    #[tokio::test]
    async fn a_monitor_reaches_an_agent_that_can_work() {
        let w = World::new().await;
        let given = json!({ "title": "Release", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        w.end_runs().await;
        let store = &w.state.store;
        let mut looks = looks_in(60, json!({}));
        looks["status"] = json!("in_review");
        w.alters(&w.ann, task, looks).await;
        let later = |hours| paperclip_domain::now() + time::Duration::hours(hours);
        let writer = w.writer.to_string();
        w.run(
            "UPDATE agents SET status = 'paused' WHERE id = ?",
            &[&writer],
        )
        .await;
        assert_eq!(
            task_monitors::check_due(&w.state, later(2)).await.unwrap(),
            0
        );
        assert!(w.awaits(task).await.is_empty());
        let look = check_monitor(
            State(w.state.clone()),
            w.ann.clone(),
            Path(task.to_string()),
        );
        assert_eq!(status_of(look.await), 409);
        assert!(
            store
                .task_monitor(task)
                .await
                .unwrap()
                .unwrap()
                .is_scheduled
        );

        w.run("UPDATE agents SET status = 'idle' WHERE id = ?", &[&writer])
            .await;
        assert_eq!(
            task_monitors::check_due(&w.state, later(3)).await.unwrap(),
            1
        );
        let run = store.claim_next_run(w.writer).await.unwrap().unwrap();
        let checked = store.checkout_issue(task, w.writer, run.id).await.unwrap();
        assert_eq!(checked.status, IssueStatus::InReview);
    }

    #[tokio::test]
    async fn a_task_made_for_a_monitor_counts_as_made_by_its_run() {
        let w = World::new().await;
        let given = json!({ "title": "Release", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let agent = w.works_for_ann(task).await;
        let store = &w.state.store;
        let later = |minutes| paperclip_domain::now() + time::Duration::minutes(minutes);
        let looks = || {
            let timeout = paperclip_db::fmt_time(later(70));
            looks_in(
                60,
                json!({ "timeoutAt": timeout, "recoveryPolicy": "create_recovery_issue" }),
            )
        };

        // What reads for everybody makes no work for anyone.
        let mut everybody = agent.clone();
        if let Actor::Agent {
            responsible_user_id,
            ..
        } = &mut everybody
        {
            *responsible_user_id = crate::auth::EVERYBODY.to_owned();
        }
        let refused = w.tries(&everybody, task, looks()).await;
        assert_eq!(status_of(refused), 403);

        w.run(
            "UPDATE issues SET reads_open_only = 1 WHERE id = ?",
            &[&task.to_string()],
        )
        .await;
        let mut made = Vec::new();
        for _ in 0..2 {
            w.alters(&agent, task, looks()).await;
            task_monitors::check_due(&w.state, later(90)).await.unwrap();
            let one: Vec<String> = sqlx::query_scalar(
                "SELECT id FROM issues WHERE parent_id = ? AND reads_open_only = 1",
            )
            .bind(task.to_string())
            .fetch_all(store.pool())
            .await
            .unwrap();
            made.push(one);
        }
        // The one that is open is used again.
        assert_eq!(made[0].len(), 1);
        assert_eq!(made[0], made[1]);
        let run = run_of(&agent);
        let reach = store.reach_of(w.company, w.writer, Some(run)).await;
        assert_eq!(reach.unwrap().created, 1);

        // It makes no more of them itself.
        let next = made[0][0].parse().unwrap();
        assert_eq!(w.awaits(next).await[0], "issue_monitor_recovery_issue");
        assert_eq!(status_of(w.tries(&w.ann, next, looks()).await), 422);
    }

    #[tokio::test]
    async fn somebody_can_have_an_agent_look_now() {
        let w = World::new().await;
        let given = json!({ "title": "Release", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let agent = w.works_for_ann(task).await;
        let look =
            |by: &Actor| check_monitor(State(w.state.clone()), by.clone(), Path(task.to_string()));
        assert_eq!(status_of(look(&w.ann).await), 409);
        w.alters(&agent, task, looks_in(60, json!({ "maxAttempts": 1 })))
            .await;
        assert_eq!(status_of(look(&w.ann).await), 200);
        assert_eq!(w.awaits(task).await, ["issue_monitor_due"]);
        assert_eq!(status_of(look(&w.ann).await), 409);
        // That was the only time it wanted to look.
        let again = looks_in(60, json!({ "maxAttempts": 1 }));
        assert_eq!(status_of(w.tries(&agent, task, again).await), 422);
        w.alters(&agent, task, looks_in(60, json!({ "maxAttempts": 2 })))
            .await;
    }

    fn run_of(agent: &Actor) -> Uuid {
        let Actor::Agent { run_id, .. } = agent else {
            panic!("no agent");
        };
        run_id.unwrap()
    }

    #[tokio::test]
    async fn a_task_is_changed_and_talked_about_in_one_call() {
        let w = World::new().await;
        let given = json!({ "title": "Fix it", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let agent = w.works_for_ann(task).await;
        let done = json!({ "status": "done", "comment": "It works now." });
        let shown = w.tries(&agent, task, done).await.unwrap();
        assert_eq!(shown.status(), StatusCode::OK);
        let shown = axum::body::to_bytes(shown.into_body(), usize::MAX).await;
        let shown: Value = serde_json::from_slice(&shown.unwrap()).unwrap();
        assert_eq!(shown["status"], "done");
        assert_eq!(shown["comment"]["body"], "It works now.");
        w.end_runs().await;

        // With a status of its own, a comment does not open the task again.
        let still = json!({ "status": "cancelled", "comment": "Not needed." });
        w.alters(&w.ann, task, still).await;
        assert_eq!(w.status_now(task).await, IssueStatus::Cancelled);
        assert!(w.awaits(task).await.is_empty());
        w.alters(&w.ann, task, json!({ "comment": "It is, after all." }))
            .await;
        assert_eq!(w.status_now(task).await, IssueStatus::Todo);
        assert_eq!(w.awaits(task).await, ["issue_reopened_via_comment"]);
        assert_eq!(w.words(task).await.len(), 3);

        // Nothing is saved when a part of it is refused.
        let far = json!({ "title": "New", "comment": "x", "attachmentIds": [Uuid::now_v7()] });
        assert!(w.tries(&w.ann, task, far).await.is_err());
        let once = json!({ "comment": "Once.", "commentClientRequestId": "a" });
        w.alters(&w.ann, task, once).await;
        let twice = json!({ "title": "New", "comment": "Once.", "commentClientRequestId": "a" });
        assert_eq!(status_of(w.tries(&w.ann, task, twice).await), 409);
        for alone in [
            json!({ "title": "New", "attachmentIds": [] }),
            json!({ "title": "New", "resume": true }),
            json!({ "title": "New", "interrupt": true }),
        ] {
            assert_eq!(status_of(w.tries(&w.ann, task, alone).await), 400);
        }
        let now = w.state.store.get_issue(task).await.unwrap();
        assert_eq!(now.title, "Fix it");
        assert_eq!(w.words(task).await.len(), 4);

        // An agent may do so with other tasks too.
        let other = w.files_task(&w.ann, json!({ "title": "Other" })).await;
        let both = json!({ "comment": "See this.", "title": "Mine" });
        w.alters(&agent, other, both).await;
        assert_eq!(w.words(other).await, ["See this."]);
        let now = w.state.store.get_issue(other).await.unwrap();
        assert_eq!(now.title, "Mine");
    }

    #[tokio::test]
    async fn a_person_can_interrupt_with_what_they_say() {
        let w = World::new().await;
        let given = json!({ "title": "Fix it", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let agent = w.works_for_ann(task).await;
        let stop = json!({ "comment": "Stop, use blue.", "interrupt": true });
        assert_eq!(status_of(w.tries(&agent, task, stop.clone()).await), 403);
        assert_eq!(
            w.run_status(run_of(&agent)).await,
            HeartbeatRunStatus::Running
        );
        w.alters(&w.ann, task, stop).await;
        assert_eq!(
            w.run_status(run_of(&agent)).await,
            HeartbeatRunStatus::Cancelled
        );
        let next = w.state.store.claim_next_run(w.writer).await.unwrap();
        let next = next.unwrap().id;
        let told = w
            .state
            .store
            .claimed_queued_comments(w.company, task, next)
            .await;
        assert_eq!(told.unwrap()[0].body, "Stop, use blue.");
    }

    #[tokio::test]
    async fn a_change_that_is_refused_stops_no_run() {
        let w = World::new().await;
        let secret = json!({ "title": "Secret", "visibility": "private" });
        let secret = w.files_task(&w.ann, secret).await;
        let part = json!({ "title": "Part", "parentId": secret, "assigneeAgentId": w.writer });
        let part = w.files_task(&w.ann, part).await;
        let agent = w.works_for_ann(part).await;
        // Only the store knows that a part of a private task stays private.
        let mut open = json!({ "visibility": "open", "comment": "Stop.", "interrupt": true });
        assert!(w.tries(&w.ann, part, open.clone()).await.is_err());
        let run = run_of(&agent);
        assert_eq!(w.run_status(run).await, HeartbeatRunStatus::Running);
        assert!(w.words(part).await.is_empty());
        open["visibility"] = json!("private");
        w.alters(&w.ann, part, open).await;
        assert_eq!(w.run_status(run).await, HeartbeatRunStatus::Cancelled);
    }

    #[tokio::test]
    async fn a_task_that_is_taken_away_stops_its_run() {
        let w = World::new().await;
        let given = json!({ "title": "Fix it", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given.clone()).await;
        let agent = w.works_for_ann(task).await;
        w.alters(&w.ann, task, json!({ "priority": "high" })).await;
        let run = run_of(&agent);
        assert_eq!(w.run_status(run).await, HeartbeatRunStatus::Running);
        let mine = json!({ "assigneeUserId": board_user_id(&w.ann) });
        w.alters(&w.ann, task, mine.clone()).await;
        assert_eq!(w.run_status(run).await, HeartbeatRunStatus::Cancelled);

        // One that hands it on itself still finishes.
        let task = w.files_task(&w.ann, given).await;
        let agent = w.works_for_ann(task).await;
        w.alters(&agent, task, mine).await;
        let run = run_of(&agent);
        assert_eq!(w.run_status(run).await, HeartbeatRunStatus::Running);
    }

    #[tokio::test]
    async fn a_task_can_be_made_to_wait_for_others() {
        let w = World::new().await;
        let first = w.files_task(&w.ann, json!({ "title": "First" })).await;
        let given = json!({
            "title": "Then", "assigneeAgentId": w.writer, "blockedByIssueIds": [first, first],
        });
        let then = w.files_task(&w.ann, given).await;
        let store = &w.state.store;
        assert_eq!(store.blockers_of(w.company, then).await.unwrap(), [first]);
        assert!(w.awaits(then).await.is_empty());
        let begin = json!({ "status": "in_progress" });
        assert_eq!(status_of(w.tries(&w.ann, then, begin.clone()).await), 422);
        assert_eq!(status_of(w.tries(&w.ann, first, begin).await), 422);
        for wrong in [json!([then]), json!([first]), json!([Uuid::nil()])] {
            let wrong = json!({ "blockedByIssueIds": wrong, "title": "New", "comment": "x" });
            assert_eq!(status_of(w.tries(&w.ann, first, wrong).await), 422);
        }
        assert_eq!(store.get_issue(first).await.unwrap().title, "First");
        assert!(w.words(first).await.is_empty());

        // One that Ann may not see stays when she says what it waits for.
        let secret = json!({ "title": "Secret", "visibility": "private" });
        let secret = w.files_task(&w.ben, secret).await;
        w.holds_up(secret, then).await;
        let wrong = json!({ "blockedByIssueIds": [secret] });
        assert_eq!(status_of(w.tries(&w.ann, then, wrong).await), 422);
        w.alters(&w.ann, then, json!({ "blockedByIssueIds": [] }))
            .await;
        assert_eq!(store.blockers_of(w.company, then).await.unwrap(), [secret]);
        let begin = json!({ "status": "in_progress", "blockedByIssueIds": [] });
        assert_eq!(status_of(w.tries(&w.ann, then, begin).await), 422);
        w.alters(&w.ben, then, json!({ "blockedByIssueIds": [first] }))
            .await;
        // The feed names it only to those who see it.
        let task = store.get_issue(then).await.unwrap();
        for (who, sees) in [(&w.ann, false), (&w.ben, true)] {
            let feed = read_issue_recent_activity(&w.state, who, &task, 50);
            let feed = json!(feed.await.unwrap()).to_string();
            assert!(feed.contains("issue.blockers_updated"));
            assert_eq!(feed.contains(&secret.to_string()), sees, "{feed}");
        }
        w.alters(&w.ann, first, json!({ "status": "done" })).await;
        assert_eq!(w.awaits(then).await, ["issue_blockers_resolved"]);

        // One that nobody has to wait for any more goes on as well.
        let gone = w.files_task(&w.ann, json!({ "title": "Gone" })).await;
        let last = json!({
            "title": "Last", "assigneeAgentId": w.writer, "blockedByIssueIds": [gone],
        });
        let last = w.files_task(&w.ann, last).await;
        w.alters(&w.ann, gone, json!({ "status": "cancelled" }))
            .await;
        assert!(w.awaits(last).await.is_empty());
        // Not while something else is in the way.
        let mut other = blocked();
        other["blockedByIssueIds"] = json!([]);
        w.alters(&w.ann, last, other).await;
        assert!(w.awaits(last).await.is_empty());
        w.alters(&w.ann, last, json!({ "blockedByIssueIds": [gone] }))
            .await;
        w.alters(&w.ann, last, json!({ "blockedByIssueIds": [] }))
            .await;
        assert_eq!(w.awaits(last).await, ["issue_blockers_resolved"]);
    }

    #[tokio::test]
    async fn an_agent_does_not_take_up_what_it_may_not() {
        let w = World::new().await;
        let first = w.files_task(&w.ann, json!({ "title": "First" })).await;
        let given = json!({ "title": "Then", "assigneeAgentId": w.writer });
        let then = w.files_task(&w.ann, given).await;
        let agent = w.works_for_ann(then).await;
        let waits = json!({ "status": "blocked", "blockedByIssueIds": [first] });
        w.alters(&agent, then, waits).await;
        for go_on in [
            json!({ "status": "todo" }),
            json!({ "status": "todo", "blockedByIssueIds": [first] }),
        ] {
            assert_eq!(status_of(w.tries(&agent, then, go_on).await), 409);
        }
        let free = json!({ "status": "todo", "blockedByIssueIds": [] });
        w.alters(&agent, then, free).await;
        assert_eq!(w.status_now(then).await, IssueStatus::Todo);

        w.alters(&agent, then, json!({ "status": "done" })).await;
        let bounded = json!({ "authorizationPolicy": {
            "trustPreset": "low_trust_review",
            "trustBoundary": { "companyId": w.company, "issueIds": [then] },
        } });
        w.run("UPDATE agents SET permissions = ?", &[&bounded.to_string()])
            .await;
        let open = json!({ "status": "todo" });
        assert_eq!(status_of(w.tries(&agent, then, open).await), 403);
        assert_eq!(w.status_now(then).await, IssueStatus::Done);
    }

    #[tokio::test]
    async fn what_is_said_on_a_closed_task_takes_it_up_again() {
        let w = World::new().await;
        let given = json!({ "title": "Fix it", "status": "done", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let said = json!({ "body": "It is broken again." });
        w.speaks(&w.ann, task, said.clone()).await.unwrap();
        assert_eq!(w.status_now(task).await, IssueStatus::Todo);
        assert_eq!(w.awaits(task).await, ["issue_reopened_via_comment"]);
        let run = w.state.store.claim_next_run(w.writer).await.unwrap();
        let run = run.unwrap().id;
        let told = w
            .state
            .store
            .claimed_queued_comments(w.company, task, run)
            .await;
        assert_eq!(told.unwrap().len(), 1);

        // Nobody works on this one, and that one waits for another.
        let alone = json!({ "title": "a", "status": "done" });
        let alone = w.files_task(&w.ann, alone).await;
        w.speaks(&w.ann, alone, said.clone()).await.unwrap();
        assert_eq!(w.status_now(alone).await, IssueStatus::Done);
        let waits = json!({ "title": "b", "status": "blocked", "assigneeAgentId": w.writer });
        let waits = w.files_task(&w.ann, waits).await;
        w.holds_up(task, waits).await;
        w.speaks(&w.ann, waits, said).await.unwrap();
        assert_eq!(w.status_now(waits).await, IssueStatus::Blocked);
        let resume = json!({ "body": "Go on.", "resume": true });
        let refused = w.speaks(&w.ann, waits, resume).await;
        assert_eq!(status_of(refused), 409);
    }

    #[tokio::test]
    async fn an_agent_reopens_only_its_own_task_and_only_when_it_says_so() {
        let w = World::new().await;
        let given = json!({ "title": "Mine", "assigneeAgentId": w.writer });
        let mine = w.files_task(&w.ann, given).await;
        let agent = w.works_for_ann(mine).await;
        w.alters(&agent, mine, json!({ "status": "done" })).await;
        let said = |more: &str| {
            let mut body = json!({ "body": "One more thing." });
            if !more.is_empty() {
                body[more] = json!(true);
            }
            body
        };
        for how in ["", "reopen"] {
            w.speaks(&agent, mine, said(how)).await.unwrap();
            assert_eq!(w.status_now(mine).await, IssueStatus::Done, "{how}");
        }
        w.speaks(&agent, mine, said("resume")).await.unwrap();
        assert_eq!(w.status_now(mine).await, IssueStatus::Todo);
        // It works on it already, so it does not start itself again and again.
        assert!(w.awaits(mine).await.is_empty());
        w.alters(&agent, mine, json!({ "status": "done" })).await;
        w.end_runs().await;
        w.speaks(&agent, mine, said("resume")).await.unwrap();
        assert_eq!(w.awaits(mine).await, ["issue_reopened_via_comment"]);

        let other = json!({ "title": "Not mine", "status": "done" });
        let other = w.files_task(&w.ann, other).await;
        let refused = w.speaks(&agent, other, said("resume")).await;
        assert_eq!(status_of(refused), 409);
    }

    #[tokio::test]
    async fn a_run_speaks_for_who_wants_it_and_not_for_whose_task_it_is() {
        let w = World::new().await;
        let whole = w.files_task(&w.ann, json!({ "title": "Ann's" })).await;
        let part = json!({ "title": "Tell me", "parentId": whole, "assigneeAgentId": w.writer });
        let part = w.files_task(&w.ben, part).await;
        let speaks_for = async |task: Uuid| -> Option<String> {
            sqlx::query_scalar(
                "SELECT responsible_user_id FROM heartbeat_runs WHERE issue_id = ? \
                 AND status = 'queued'",
            )
            .bind(task.to_string())
            .fetch_one(w.state.store.pool())
            .await
            .unwrap()
        };
        assert_eq!(speaks_for(part).await, Some(board_user_id(&w.ben)));
        w.end_runs().await;
        w.alters(&w.ben, whole, json!({ "assigneeAgentId": w.writer }))
            .await;
        assert!(w.awaits(whole).await.is_empty());
        w.alters(&w.ben, whole, json!({ "status": "todo" })).await;
        assert_eq!(speaks_for(whole).await, Some(board_user_id(&w.ben)));
        w.end_runs().await;
        // Nobody wants that one: it goes on for whose task it is.
        w.alters(&w.ben, part, json!({ "status": "done" })).await;
        assert_eq!(w.awaits(whole).await, ["issue_children_completed"]);
        assert_eq!(speaks_for(whole).await, Some(board_user_id(&w.ann)));
    }

    #[tokio::test]
    async fn agents_that_talk_do_not_pile_up_runs() {
        let w = World::new().await;
        let mine = json!({ "title": "Mine", "assigneeAgentId": w.writer });
        let mine = w.files_task(&w.ann, mine).await;
        let agent = w.works_for_ann(mine).await;
        let agent_id = w.helper_agent("Bo").await;
        let theirs = w.files_task(&w.ann, json!({ "title": "Theirs" })).await;
        w.run(
            "UPDATE issues SET assignee_agent_id = ?, status = 'todo' WHERE id = ?",
            &[&agent_id.to_string(), &theirs.to_string()],
        )
        .await;
        for body in ["One.", "Two.", "Three."] {
            let body = json!({ "body": body });
            w.speaks(&agent, theirs, body).await.unwrap();
        }
        assert_eq!(w.awaits(theirs).await, ["issue_commented"]);
    }

    #[tokio::test]
    async fn a_task_that_is_done_lets_those_go_on_that_waited_for_it() {
        let w = World::new().await;
        let first = w.files_task(&w.ann, json!({ "title": "First" })).await;
        let second = w.files_task(&w.ann, json!({ "title": "Second" })).await;
        let then = json!({ "title": "Then", "status": "blocked" });
        let then = w.files_task(&w.ann, then).await;
        w.holds_up(first, then).await;
        w.holds_up(second, then).await;
        // Given to an agent, it still waits.
        let given = json!({ "assigneeAgentId": w.writer });
        w.alters(&w.ann, then, given).await;
        assert!(w.awaits(then).await.is_empty());
        w.alters(&w.ann, first, json!({ "status": "done" })).await;
        w.alters(&w.ann, second, json!({ "status": "cancelled" }))
            .await;
        assert!(w.awaits(then).await.is_empty());
        w.alters(&w.ann, second, json!({ "status": "done" })).await;
        assert_eq!(w.awaits(then).await, ["issue_blockers_resolved"]);

        // The same tasks wake it once, unless it was blocked again.
        w.end_runs().await;
        let freed = w.state.store.freed_task(w.company, then).await;
        let freed = freed.unwrap().unwrap();
        assert_eq!(freed.key(None), freed.key(None));
        w.alters(&w.ann, then, json!({ "status": "in_progress" }))
            .await;
        w.alters(&w.ann, then, blocked()).await;
        assert_eq!(w.awaits(then).await, ["issue_blockers_resolved"]);
    }

    #[tokio::test]
    async fn the_last_part_of_a_task_wakes_its_agent() {
        let w = World::new().await;
        let whole = json!({ "title": "Whole", "assigneeAgentId": w.writer });
        let whole = w.files_task(&w.ann, whole).await;
        w.end_runs().await;
        let mut parts = Vec::new();
        for title in ["a", "b"] {
            let part = json!({ "title": title, "parentId": whole });
            parts.push(w.files_task(&w.ann, part).await);
        }
        w.alters(&w.ann, parts[0], json!({ "status": "done" }))
            .await;
        assert!(w.awaits(whole).await.is_empty());
        w.alters(&w.ann, parts[1], json!({ "status": "cancelled" }))
            .await;
        assert_eq!(w.awaits(whole).await, ["issue_children_completed"]);
        // A run that closes the last part knows of it.
        let agent = w.works_for_ann(whole).await;
        let part = json!({ "title": "c", "parentId": whole, "assigneeAgentId": w.writer });
        let part = w.files_task(&agent, part).await;
        w.alters(&agent, part, json!({ "status": "done" })).await;
        assert!(w.awaits(whole).await.is_empty());
    }
}
