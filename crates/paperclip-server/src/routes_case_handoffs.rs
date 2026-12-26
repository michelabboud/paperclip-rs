//! Beginning a case with its task, handing both to the next agent, and closing
//! them (P94; TS `routes/case-handoffs.ts` and `services/case-handoffs.ts`).
//! Plan: `docs/plans/parity/p94-handing-cases-over.md`.

use std::collections::{BTreeSet, HashMap};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use paperclip_db::case_handoffs::{
    CaseOf, Handoff, HandoffActor, NewDocument, NewHandoff, TaskOf, WORKFLOW,
};
use paperclip_domain::{HeartbeatRunStatus, Issue, IssueStatus};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::UtcOffset;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, CameWith};
use crate::error::ApiError;
use crate::routes_case_documents::validate_document_key;
use crate::routes_cases::{
    LoadedCase, actor_values, assert_case_read_trusted_for_loaded, assert_enabled, body_object,
    load_case, only_its_agent, opt_uuid, present, reject_only_keys, req_trimmed,
};
use crate::routes_issues::{load_issue, ready_issue, sync_issue_title_description};
use crate::routes_privacy::{note_change, require_issue_privacy_manager};
use crate::services::agent_files::to_the_end;
use crate::services::authorization::issue_creator;
use crate::services::case_handoffs::{may_hand_on, require_trusted, see_to};
use crate::services::{task_giving, task_wakes};

const LONGEST_KEY: usize = 240;
const LONGEST_TYPE: usize = 120;
const LONGEST_TITLE: usize = 500;
const LONGEST_SUMMARY: usize = 8_000;
const LONGEST_PHASE: usize = 120;
const LONGEST_INSTRUCTIONS: usize = 20_000;
const MOST_DOCUMENTS: usize = 20;
/// Of all documents together.
const LONGEST_DOCUMENTS: usize = 200_000;
const USUAL_PAGE: i64 = 25;
const LONGEST_PAGE: i64 = 100;
const DONE: &str = "done";
const UNTRUSTED: &str =
    "Low-trust work must use its governed review path before handing off or completing case work";

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/{cid}/case-handoffs", post(hand_over))
        .route("/api/cases/{id}/handoffs", get(list))
        .route("/api/cases/{id}/handoffs/{hid}/retry", post(retry))
        .route("/api/cases/{id}/handoffs/{hid}/cancel", post(cancel))
}

fn invalid(why: impl Into<String>) -> ApiError {
    ApiError::validation(why)
}

/// What a request asks for.
#[derive(Debug, Default)]
struct Wanted {
    key: String,
    /// The case, unless it is a new one.
    case: Option<Uuid>,
    new_case: Value,
    /// None to close the case.
    to: Option<Uuid>,
    phase: String,
    instructions: String,
    case_version: Option<i64>,
    task_version: Option<i64>,
    task: Option<Uuid>,
    documents: Vec<NewDocument>,
    has_text: bool,
    workflow: Option<Option<Uuid>>,
}

fn count(body: &Value, name: &str) -> Result<Option<i64>, ApiError> {
    match body.get(name) {
        None => Ok(None),
        Some(value) => match value.as_i64().filter(|count| *count >= 0) {
            Some(count) => Ok(Some(count)),
            None => Err(invalid(format!(
                "field {name} must be a whole number from 0"
            ))),
        },
    }
}

/// A text as it was written, up to so many characters.
fn written(value: &Value, name: &str, most: usize) -> Result<String, ApiError> {
    match value.as_str() {
        Some(text) if !text.is_empty() && text.chars().count() <= most => Ok(text.to_owned()),
        _ => Err(invalid(format!(
            "field {name} must be a text of 1 to {most} characters"
        ))),
    }
}

fn read_new_case(said: &Value) -> Result<Value, ApiError> {
    body_object(said)?;
    reject_only_keys(
        said,
        &["caseType", "title", "summary", "fields", "projectId"],
    )?;
    let summary = match said.get("summary") {
        None => Value::Null,
        Some(Value::String(text)) if text.chars().count() <= LONGEST_SUMMARY => json!(text),
        Some(_) => {
            return Err(invalid(format!(
                "field summary must be a text of at most {LONGEST_SUMMARY} characters"
            )));
        }
    };
    let fields = match said.get("fields") {
        None => json!({}),
        Some(fields @ Value::Object(_)) => fields.clone(),
        Some(_) => return Err(invalid("field fields must be an object")),
    };
    Ok(json!({
        "caseType": req_trimmed(said, "caseType", 1, LONGEST_TYPE)?,
        "title": req_trimmed(said, "title", 1, LONGEST_TITLE)?,
        "summary": summary,
        "fields": fields,
        "projectId": opt_uuid(said, "projectId")?,
    }))
}

fn read_documents(said: Option<&Value>) -> Result<Vec<NewDocument>, ApiError> {
    let all = match said {
        None => return Ok(Vec::new()),
        Some(Value::Array(all)) if all.len() <= MOST_DOCUMENTS => all,
        Some(_) => {
            return Err(invalid(format!(
                "field initialDocuments must be a list of at most {MOST_DOCUMENTS} documents"
            )));
        }
    };
    let mut keys = BTreeSet::new();
    let mut documents = Vec::new();
    for one in all {
        body_object(one)?;
        reject_only_keys(one, &["key", "title", "body"])?;
        let key = one["key"].as_str().unwrap_or_default();
        let key = validate_document_key(&key.trim().to_lowercase())?;
        if key == WORKFLOW {
            return Err(invalid(
                "The workflow document key is reserved; use workflow_document_text",
            ));
        }
        if !keys.insert(key.clone()) {
            return Err(invalid("Document keys must be unique after normalization"));
        }
        let Some(body) = one["body"].as_str() else {
            return Err(invalid("field body is required"));
        };
        documents.push(NewDocument {
            key,
            title: req_trimmed(one, "title", 1, 200)?,
            body: body.to_owned(),
        });
    }
    Ok(documents)
}

impl Wanted {
    fn read(body: &Value) -> Result<Self, ApiError> {
        body_object(body)?;
        let is_end = match body.get("to") {
            None => false,
            Some(to) if to == DONE => true,
            Some(_) => return Err(invalid("field to can only be done; else use toAgentId")),
        };
        let mut allowed = vec![
            "to",
            "idempotencyKey",
            "case",
            "phase",
            "instructions",
            "expectedHandoffVersion",
            "expectedIssueStatusVersion",
        ];
        if !is_end {
            allowed.extend([
                "toAgentId",
                "bindIssueId",
                "initialDocuments",
                "workflow_document_text",
                "workflowId",
            ]);
        }
        reject_only_keys(body, &allowed)?;
        let case = &body["case"];
        body_object(case).map_err(|_| invalid("field case is required"))?;
        reject_only_keys(case, &["id", "create"])?;
        if present(case, "id") == present(case, "create") {
            return Err(invalid("field case must have either id or create"));
        }
        let mut wanted = Self {
            key: req_trimmed(body, "idempotencyKey", 1, LONGEST_KEY)?,
            case: opt_uuid(case, "id")?,
            instructions: written(&body["instructions"], "instructions", LONGEST_INSTRUCTIONS)?,
            case_version: count(body, "expectedHandoffVersion")?,
            task_version: count(body, "expectedIssueStatusVersion")?,
            ..Self::default()
        };
        if present(case, "create") {
            wanted.new_case = read_new_case(&case["create"])?;
        } else if wanted.case.is_none() {
            return Err(invalid("field id is required"));
        }
        if wanted.case.is_some() && wanted.case_version.is_none() {
            return Err(invalid(
                "expectedHandoffVersion is required for an existing case",
            ));
        }
        if is_end {
            if wanted.case.is_none() {
                return Err(invalid("Only a case that is there can be closed"));
            }
            if !matches!(body.get("phase"), None | Some(Value::String(_)))
                || body["phase"].as_str().is_some_and(|phase| phase != DONE)
            {
                return Err(invalid("field phase can only be done"));
            }
            if wanted.task_version.is_none() {
                return Err(invalid("expectedIssueStatusVersion is required"));
            }
            wanted.phase = DONE.to_owned();
            return Ok(wanted);
        }
        wanted.phase = req_trimmed(body, "phase", 1, LONGEST_PHASE)?;
        wanted.to = opt_uuid(body, "toAgentId")?;
        wanted.task = opt_uuid(body, "bindIssueId")?;
        wanted.documents = read_documents(body.get("initialDocuments"))?;
        if present(body, "workflowId") {
            wanted.workflow = Some(opt_uuid(body, "workflowId")?);
        }
        if let Some(text) = body.get("workflow_document_text") {
            let text = written(text, "workflow_document_text", LONGEST_DOCUMENTS)?;
            if text.trim().is_empty() {
                return Err(invalid("Workflow document text must not be blank"));
            }
            wanted.has_text = true;
            let document = NewDocument {
                key: WORKFLOW.to_owned(),
                title: "Workflow".to_owned(),
                body: text,
            };
            wanted.documents.insert(0, document);
        }
        wanted.fits_together()?;
        Ok(wanted)
    }

    fn fits_together(&self) -> Result<(), ApiError> {
        if self.to.is_none() {
            return Err(invalid("field toAgentId is required"));
        }
        let has_others = self.documents.len() > usize::from(self.has_text);
        if self.task.is_some() {
            if self.task_version.is_none() {
                return Err(invalid(
                    "expectedIssueStatusVersion is required when binding an existing task",
                ));
            }
            if has_others {
                return Err(invalid(
                    "Initial documents require a newly created primary task",
                ));
            }
            if self.case.is_some() && self.has_text {
                return Err(invalid(
                    "Workflow text cannot be supplied when binding an existing case to a task",
                ));
            }
        }
        if self.has_text && self.workflow.is_some() {
            return Err(invalid(
                "Provide workflowId or workflow_document_text, not both",
            ));
        }
        if self.case.is_none() && !self.has_workflow() {
            return Err(invalid(
                "workflow_document_text or workflowId is required when creating a case",
            ));
        }
        let length = self.documents.iter().map(|one| one.body.chars().count());
        if length.sum::<usize>() > LONGEST_DOCUMENTS {
            return Err(invalid(format!(
                "Workflow and initial document bodies must total at most {LONGEST_DOCUMENTS} \
                 characters"
            )));
        }
        Ok(())
    }

    fn has_workflow(&self) -> bool {
        self.has_text || self.workflow.flatten().is_some()
    }

    /// The same for the same request, however it is written.
    fn fingerprint(&self) -> String {
        let documents = self.documents.iter();
        let documents: Vec<_> = documents
            .map(|one| json!([one.key, one.title, one.body]))
            .collect();
        // Its keys are sorted.
        let all = json!({
            "case": self.case, "newCase": self.new_case, "to": self.to, "phase": self.phase,
            "instructions": self.instructions, "caseVersion": self.case_version,
            "taskVersion": self.task_version, "task": self.task, "documents": documents,
            "workflow": self.workflow.map(|id| json!([id])),
        });
        let digest = Sha256::digest(all.to_string().as_bytes());
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

/// The task that the run of an agent works on, which has to be its own.
async fn task_at_work(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
) -> Result<Option<Issue>, ApiError> {
    let Actor::Agent {
        agent_id,
        run_id: Some(run),
        ..
    } = actor
    else {
        return Ok(None);
    };
    let run = state.store.get_run(*run).await?;
    if run.company_id != company || run.status != HeartbeatRunStatus::Running {
        return Err(ApiError::conflict(
            "Source run no longer has execution authority",
        ));
    }
    let not_its = || ApiError::conflict("Source run no longer owns its task");
    let task = state
        .store
        .get_issue(run.issue_id.ok_or_else(not_its)?)
        .await?;
    if task.assignee_agent_id != Some(*agent_id) || task.assignee_user_id.is_some() {
        return Err(not_its());
    }
    task_giving::may_change(state, actor, &task).await?;
    Ok(Some(task))
}

async fn main_task(state: &AppState, case: &LoadedCase) -> Result<Option<Uuid>, ApiError> {
    let main = state.store.main_task_of(case.company_id, case.case_id);
    Ok(main.await?.map(|(task, _)| task))
}

fn project_of(case: &LoadedCase) -> Option<Uuid> {
    case.row["projectId"]
        .as_str()
        .and_then(|id| id.parse().ok())
}

/// Whether somebody may close a case with this main task.
async fn may_close(state: &AppState, actor: &Actor, task: &Issue) -> Result<(), ApiError> {
    if let Actor::Agent { agent_id, .. } = actor
        && (task.assignee_agent_id != Some(*agent_id) || task.assignee_user_id.is_some())
    {
        return Err(only_its_agent(task.id, task.assignee_agent_id));
    }
    task_giving::may_change(state, actor, task).await
}

/// The task as it is, for one that is there already.
struct Known {
    task: Issue,
    version: i64,
}

/// What the main task of a case is, or the one that becomes it.
async fn known_task(
    state: &AppState,
    actor: &Actor,
    wanted: &Wanted,
    (case, at_work): (Option<&LoadedCase>, Option<&Issue>),
) -> Result<Option<Known>, ApiError> {
    let main = match case {
        Some(case) => main_task(state, case).await?,
        None => None,
    };
    if main.is_some() && wanted.task.is_some() {
        return Err(invalid("The case already has its primary task"));
    }
    let Some(id) = main.or(wanted.task) else {
        if wanted.to.is_none() {
            return Err(invalid(
                "Terminal handoff requires an existing primary task",
            ));
        }
        if !wanted.has_workflow() {
            return Err(invalid(
                "workflowId or workflow_document_text is required when creating the primary task",
            ));
        }
        return Ok(None);
    };
    if case.is_some() && !wanted.documents.is_empty() {
        return Err(invalid(
            "Workflow text and initial documents are only accepted when starting a new primary \
             task",
        ));
    }
    let version = wanted
        .task_version
        .ok_or_else(|| invalid("expectedIssueStatusVersion is required for an existing task"))?;
    let task = load_issue(state, actor, id).await?;
    if at_work.is_some_and(|at_work| at_work.id != task.id) && wanted.to.is_none() {
        return Err(ApiError::conflict("Another execution owns this task"));
    }
    match wanted.to {
        None => may_close(state, actor, &task).await?,
        Some(to) => {
            if let Actor::Agent { agent_id, .. } = actor
                && (task.assignee_agent_id != Some(*agent_id) || task.assignee_user_id.is_some())
            {
                return Err(ApiError::forbidden(
                    "Agents may hand off only their own task",
                ));
            }
            task_giving::may_change(state, actor, &task).await?;
            may_hand_on(state, actor, &task, to).await?;
            task_wakes::may_go_on(state, actor, &task, to).await?;
        }
    }
    if state.store.is_untrusted_task(task.id).await? {
        return Err(ApiError::forbidden(UNTRUSTED));
    }
    let place = (task.id, task.project_id);
    let refused = || ApiError::forbidden(UNTRUSTED);
    task_giving::require_trust(state, actor, task.company_id, place, refused).await?;
    Ok(Some(Known { task, version }))
}

/// Where a new main task belongs: its project, and the task above it.
async fn place_of_new(
    state: &AppState,
    actor: &Actor,
    wanted: &Wanted,
    (case, at_work): (Option<&LoadedCase>, Option<&Issue>),
) -> Result<(Option<Uuid>, Option<Uuid>), ApiError> {
    let store = &state.store;
    let mut project = match case {
        Some(case) => project_of(case),
        None => opt_uuid(&wanted.new_case, "projectId")?,
    };
    // Of several, none is above the others: these have to be open to all, which
    // is looked at when it is saved.
    let source = match case {
        Some(case) => match store.source_tasks_of_case(case.case_id).await?[..] {
            [one] => Some(store.get_issue(one).await?),
            _ => None,
        },
        None => None,
    };
    if let Some(source) = &source {
        if project.is_some() && project != source.project_id {
            return Err(invalid(
                "Case project and retained task boundary must agree before starting work",
            ));
        }
        project = source.project_id;
    }
    let is_needed = source.as_ref().is_some_and(|one| one.visibility != "open");
    let above = source.as_ref().or(at_work);
    if project.is_none() && source.is_none() {
        let usual = at_work.filter(|task| task.conversation_agent_id.is_none());
        project = usual.and_then(|task| task.project_id);
    }
    // Whether they may read that is looked at with the rest of the task.
    let Some(above) = above else {
        return Ok((project, None));
    };
    // Work goes on without the task above when nothing can be put below that,
    // unless it is private: then others would read of it.
    let could = async {
        let above = load_issue(state, actor, above.id).await?;
        if above.conversation_agent_id.is_some() {
            return Err(invalid("A conversation is no task to work on"));
        }
        task_giving::may_change(state, actor, &above).await?;
        let given = task_giving::Given::New {
            project,
            parent: Some(above.id),
        };
        let to = (wanted.to, None);
        task_giving::may_give(state, actor, above.company_id, given, to).await
    };
    match could.await {
        Ok(()) => Ok((project, Some(above.id))),
        Err(err) if err.status().is_server_error() => Err(err),
        Err(_) if is_needed => Err(ApiError::forbidden(
            "Retained private source task does not allow creating delegated work",
        )),
        Err(_) => Ok((project, None)),
    }
}

/// Who asks, to be saved.
fn asker(actor: &Actor, parts: &Parts) -> Result<HandoffActor, ApiError> {
    let (kind, user, agent) = actor_values(actor);
    let id = user.or_else(|| agent.map(|id| id.to_string()));
    let id = id.ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    let came_with = serde_json::to_string(&CameWith::of(parts, actor)?);
    Ok(HandoffActor {
        kind,
        id,
        by: issue_creator(actor),
        came_with: came_with.map_err(|err| ApiError::internal(err.to_string()))?,
    })
}

type Told = (StatusCode, Json<Value>);

async fn told(
    state: &AppState,
    actor: &Actor,
    handoff: &Handoff,
    is_again: bool,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let task = state.store.get_issue(handoff.task).await?;
    let is_its_run = handoff.source_run.is_some() && handoff.source_run == actor.run_id();
    let must_end = handoff.to.is_some() && is_its_run && handoff.state != "cancelled";
    let status = if is_again {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    let answer = json!({
        "handoffId": handoff.id, "caseId": handoff.case, "taskId": task.id,
        "taskIdentifier": task.identifier, "handoffVersion": handoff.version,
        "state": handoff.state, "destinationKind": handoff.shown["destinationKind"],
        "completedAt": handoff.shown["completedAt"], "callerMustYield": must_end,
        "replayed": is_again,
    });
    Ok((status, Json(answer)))
}

async fn hand_over(
    State(state): State<AppState>,
    parts: Parts,
    actor: Actor,
    Path(company): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    assert_enabled(&state).await?;
    let company = Uuid::parse_str(&company).map_err(|_| ApiError::resource_not_found())?;
    actor.require_company(company)?;
    let wanted = Wanted::read(&body)?;
    let asker = asker(&actor, &parts)?;
    // Else it could be saved and nobody be told of it.
    to_the_end(async move {
        let fingerprint = wanted.fingerprint();
        let key = wanted.key.clone();
        if let Some(told) =
            told_before(&state, &actor, (company, &asker), (&key, &fingerprint)).await?
        {
            return Ok(told);
        }
        let done = hand_it_over(
            &state,
            &actor,
            (company, &fingerprint),
            wanted,
            asker.clone(),
        );
        match done.await {
            Err(err) if err.status().is_client_error() => {
                // The same can have been asked for at once, and be done since.
                let of = (company, &asker);
                let told = told_before(&state, &actor, of, (&key, &fingerprint)).await;
                told.ok().flatten().ok_or(err)
            }
            done => done,
        }
    })
    .await
}

/// What became of the same request, when it was sent before.
async fn told_before(
    state: &AppState,
    actor: &Actor,
    (company, asker): (Uuid, &HandoffActor),
    (key, fingerprint): (&str, &str),
) -> Result<Option<Told>, ApiError> {
    let before = state.store.handoff_before(company, asker, key, fingerprint);
    let Some(before) = before.await? else {
        return Ok(None);
    };
    load_case(state, actor, &before.case.to_string()).await?;
    Ok(Some(told(state, actor, &before, true).await?))
}

async fn hand_it_over(
    state: &AppState,
    actor: &Actor,
    (company, fingerprint): (Uuid, &str),
    mut wanted: Wanted,
    mut asker: HandoffActor,
) -> Result<Told, ApiError> {
    let store = &state.store;
    let at_work = task_at_work(state, actor, company).await?;
    let case = match wanted.case {
        Some(id) => {
            let case = load_case(state, actor, &id.to_string()).await?;
            if case.company_id != company {
                return Err(ApiError::resource_not_found());
            }
            require_trusted(state, company, case.case_id, project_of(&case)).await?;
            Some(case)
        }
        None => None,
    };
    let of = (case.as_ref(), at_work.as_ref());
    let known = known_task(state, actor, &wanted, of).await?;
    let is_new = known.is_none();
    let task = match known {
        Some(known) => TaskOf::There(known.task.id, known.version, &wanted.documents),
        None => {
            let (project, parent) = place_of_new(state, actor, &wanted, of).await?;
            let said = case.as_ref().map_or(&wanted.new_case, |case| &case.row);
            let title = said["title"].clone();
            let words = match said["summary"].as_str() {
                Some(summary) if !summary.is_empty() => json!(summary),
                _ => title.clone(),
            };
            let new = json!({
                "title": title, "description": words, "status": "todo", "projectId": project,
                "parentId": parent, "assigneeAgentId": wanted.to,
            });
            let new = serde_json::from_value(new);
            let new = new.map_err(|err| ApiError::internal(err.to_string()))?;
            let ready = ready_issue(state, actor, company, None, new).await?;
            let (new, by) = ready.taken();
            if by.trust.is_some() {
                return Err(ApiError::forbidden(UNTRUSTED));
            }
            asker.by = by;
            if case.is_none() {
                wanted.new_case["projectId"] = json!(project);
            }
            TaskOf::New(Box::new(new), &wanted.documents)
        }
    };
    let new = NewHandoff {
        company,
        key: &wanted.key,
        fingerprint,
        actor: &asker,
        case: match (wanted.case, wanted.case_version) {
            (Some(case), Some(version)) => CaseOf::There(case, version),
            _ => CaseOf::New(&wanted.new_case),
        },
        task,
        to: wanted.to,
        phase: &wanted.phase,
        instructions: &wanted.instructions,
        workflow: wanted.workflow,
    };
    let (handoff, is_again) = store.hand_over(&new).await?;
    if is_again {
        return told(state, actor, &handoff, true).await;
    }
    state.log_bell.ring(company);
    let task = store.get_issue(handoff.task).await?;
    if is_new {
        let details = json!({
            "identifier": task.identifier, "status": task.status, "projectId": task.project_id,
            "parentId": task.parent_id, "assigneeAgentId": task.assignee_agent_id,
            "source": "case_handoff", "createdByRequest": true,
        });
        let entity = ("issue", task.id);
        note_change(state, actor, company, "issue.created", entity, &details).await;
        if let Err(err) = sync_issue_title_description(state, &task).await {
            tracing::error!(%err, issue = %task.id, "which tasks a new one names is not known");
        }
    }
    // What waits for the end of a task or a run is seen to when that is over.
    let is_due = match handoff.state.as_str() {
        "pending_dispatch" => true,
        "awaiting_completion" => task.status == IssueStatus::Done,
        _ => false,
    };
    if is_due && let Err(err) = see_to(state, handoff.id).await {
        tracing::error!(%err, handoff = %handoff.id, "a handoff is seen to later");
    }
    let now = store.handoff_of_case(handoff.case, handoff.id).await?;
    told(state, actor, now.as_ref().unwrap_or(&handoff), false).await
}

fn encode_cursor(handoff: &Handoff) -> String {
    let last = json!({ "at": handoff.created_at, "id": handoff.id });
    URL_SAFE_NO_PAD.encode(last.to_string())
}

/// As times are saved.
fn read_time(raw: &str) -> Option<String> {
    let at = OffsetDateTime::parse(raw, &Rfc3339).ok()?;
    let at = at.checked_to_offset(UtcOffset::UTC)?;
    Some(paperclip_db::fmt_time(at))
}

fn decode_cursor(cursor: &str) -> Option<(String, String)> {
    let last = URL_SAFE_NO_PAD.decode(cursor).ok()?;
    let last: Value = serde_json::from_slice(&last).ok()?;
    let id = Uuid::parse_str(last["id"].as_str()?).ok()?;
    Some((read_time(last["at"].as_str()?)?, id.to_string()))
}

/// Whether somebody may call an open one off.
async fn may_control(
    state: &AppState,
    actor: &Actor,
    handoff: &Handoff,
) -> Result<Issue, ApiError> {
    let task = load_issue(state, actor, handoff.task).await?;
    if handoff.to.is_none() {
        may_close(state, actor, &task).await?;
        return Ok(task);
    }
    if let Actor::Agent {
        agent_id, run_id, ..
    } = actor
    {
        let asked = handoff.actor_kind == "agent" && handoff.actor_id == agent_id.to_string();
        if !asked && task.assignee_agent_id != Some(*agent_id) {
            return Err(ApiError::forbidden(
                "Agents may change only handoffs of their own task",
            ));
        }
        if run_id.is_some() && *run_id == handoff.source_run {
            return Err(ApiError::conflict(
                "This run handed off the task and must end its turn",
            ));
        }
    } else if task.visibility != "open" {
        require_issue_privacy_manager(state, actor, &task).await?;
    }
    // Whether the other one can get it is no matter for that.
    Ok(task)
}

async fn list(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(asked): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    assert_enabled(&state).await?;
    let limit = match asked.get("limit") {
        None => USUAL_PAGE,
        Some(raw) => {
            let limit = raw.parse().ok();
            let limit = limit.filter(|limit| (1..=LONGEST_PAGE).contains(limit));
            limit.ok_or_else(|| {
                invalid(format!("limit must be a whole number up to {LONGEST_PAGE}"))
            })?
        }
    };
    let before = match (asked.get("cursor"), asked.get("before")) {
        (Some(cursor), _) => {
            Some(decode_cursor(cursor).ok_or_else(|| invalid("Invalid handoff cursor"))?)
        }
        (None, Some(before)) => {
            let at = read_time(before).ok_or_else(|| invalid("before must be a time"))?;
            Some((at, String::new()))
        }
        (None, None) => None,
    };
    let case = load_case(&state, &actor, &id).await?;
    assert_case_read_trusted_for_loaded(&state, &actor, &case).await?;
    let store = &state.store;
    let before = before.as_ref().map(|(at, id)| (at.as_str(), id.as_str()));
    let mut all = store
        .handoffs_of_case(case.case_id, before, limit + 1)
        .await?;
    let has_more = i64::try_from(all.len()).unwrap_or(i64::MAX) > limit;
    if has_more {
        all.pop();
    }
    let next = all.last().filter(|_| has_more).map(encode_cursor);
    let mut can_control = false;
    if let Some(open) = all.iter().find(|one| one.is_open()) {
        can_control = match may_control(&state, &actor, open).await {
            Ok(_) => true,
            Err(err) if err.status().is_server_error() => return Err(err),
            Err(_) => false,
        };
    }
    let mut names = HashMap::new();
    for agent in store.list_agents(case.company_id).await? {
        names.insert(agent.id, agent.name);
    }
    let name_of = |id: Option<Uuid>| id.and_then(|id| names.get(&id));
    let items: Vec<_> = all
        .into_iter()
        .map(|one| {
            let (to, from) = (name_of(one.to), name_of(one.from));
            let mut shown = one.shown;
            shown["toAgentName"] = json!(to);
            shown["fromAgentName"] = json!(from);
            shown["canControl"] = json!(can_control);
            shown
        })
        .collect();
    Ok(Json(json!({
        "items": items, "nextCursor": next, "canControl": can_control,
    })))
}

async fn found(
    state: &AppState,
    actor: &Actor,
    (case, id): (&str, &str),
) -> Result<(Handoff, Issue), ApiError> {
    let not_found = || ApiError::not_found("Handoff not found");
    let id = Uuid::parse_str(id).map_err(|_| not_found())?;
    let case = load_case(state, actor, case).await?;
    let handoff = state.store.handoff_of_case(case.case_id, id).await?;
    let handoff = handoff.ok_or_else(not_found)?;
    let task = may_control(state, actor, &handoff).await?;
    Ok((handoff, task))
}

async fn retry(
    State(state): State<AppState>,
    actor: Actor,
    Path((case, id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    assert_enabled(&state).await?;
    let (handoff, task) = found(&state, &actor, (&case, &id)).await?;
    // The end of a task is seen to by itself.
    let Some(to) = handoff.to.filter(|_| handoff.is_open()) else {
        return Ok(Json(handoff.shown));
    };
    may_hand_on(&state, &actor, &task, to).await?;
    to_the_end(async move {
        state.store.hurry_handoff(&handoff).await?;
        let entity = ("case", handoff.case);
        let details = json!({ "handoffId": handoff.id });
        let action = "case.handoff_retry_requested";
        note_change(&state, &actor, handoff.company, action, entity, &details).await;
        see_to(&state, handoff.id).await?;
        let now = state
            .store
            .handoff_of_case(handoff.case, handoff.id)
            .await?;
        Ok(Json(now.unwrap_or(handoff).shown))
    })
    .await
}

/// Also while cases are off, as what is open would go on after that.
async fn cancel(
    State(state): State<AppState>,
    parts: Parts,
    actor: Actor,
    Path((case, id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let (handoff, _) = found(&state, &actor, (&case, &id)).await?;
    if !handoff.is_open() {
        return Ok(Json(handoff.shown));
    }
    let by = asker(&actor, &parts)?;
    let why = "Cancelled by operator";
    let ended = state.store.cancel_handoff(&handoff, why, Some(&by)).await?;
    state.log_bell.ring(handoff.company);
    Ok(Json(ended.shown))
}

#[cfg(test)]
mod tests {
    use axum::http::Method;
    use paperclip_db::fmt_time;
    use paperclip_domain::{AgentRole, now};

    use super::*;
    use crate::auth::hash_agent_key;
    use crate::routes_program_identity::tests::asks;
    use crate::routes_summary_slots::tests::{World, id_in};
    use crate::services::case_handoffs::{may_ask, see_to_due};

    /// A company with a second agent, and keys for Ann and the first agent, who
    /// works for her.
    struct Desk {
        w: World,
        next: Uuid,
        ann: String,
        writer: String,
    }

    impl Desk {
        async fn new() -> Self {
            let w = World::new().await;
            let store = &w.state.store;
            let on = json!({ "enableCases": true });
            store.set_instance_experimental(&on).await.unwrap();
            let kind = "claude_local".parse().unwrap();
            let (role, config) = (AgentRole::General, json!({}));
            let next = store
                .create_agent(w.company, "Next", role, &kind, &config, None, false)
                .await
                .unwrap()
                .id;
            let ann = w.limited_key(None, None).await;
            let (key, person) = ("pcp_writer", crate::routes_issues::board_user_id(&w.ann));
            store
                .insert_agent_key(w.writer, w.company, "k", &hash_agent_key(key), &person)
                .await
                .unwrap();
            Self {
                next,
                ann,
                writer: key.to_owned(),
                w,
            }
        }

        async fn hands(&self, key: &str, body: Value) -> (u16, Value) {
            let at = format!("/api/companies/{}/case-handoffs", self.w.company);
            asks(&self.w, Some(key), ("POST", &at), body).await
        }

        async fn asks(&self, key: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
            asks(&self.w, Some(key), (method, path), body).await
        }

        /// A new case for the next agent.
        fn new_case(&self, key: &str) -> Value {
            json!({
                "idempotencyKey": key, "toAgentId": self.next, "phase": "draft",
                "case": { "create": { "caseType": "post", "title": "A post" } },
                "instructions": "Write it.", "workflow_document_text": "draft, then done",
            })
        }

        /// A task of the first agent.
        async fn own_task(&self) -> Uuid {
            let task = self.w.task("Work", "in_progress", &self.w.ann, false).await;
            self.w
                .run(
                    "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
                    &[&self.w.writer.to_string(), &task.to_string()],
                )
                .await;
            task
        }

        async fn version(&self, task: Uuid) -> i64 {
            self.w.state.store.status_version(task).await.unwrap()
        }

        /// The same for a case around this task.
        async fn around(&self, key: &str, task: Uuid) -> Value {
            let mut body = self.new_case(key);
            body["bindIssueId"] = json!(task);
            body["expectedIssueStatusVersion"] = json!(self.version(task).await);
            body
        }

        async fn text(&self, sql: &'static str) -> Option<String> {
            let store = &self.w.state.store;
            let found: Option<Option<String>> = sqlx::query_scalar(sql)
                .fetch_optional(store.pool())
                .await
                .unwrap();
            found.flatten()
        }

        async fn sees_to(&self) {
            let later = now() + time::Duration::minutes(2);
            see_to_due(&self.w.state, later).await.unwrap();
        }

        async fn state(&self) -> String {
            let sql = "SELECT state FROM case_handoffs ORDER BY created_at DESC, id DESC LIMIT 1";
            self.text(sql).await.unwrap()
        }
    }

    #[test]
    fn what_is_asked_for_has_to_fit_together() {
        let id = Uuid::now_v7();
        let good = json!({
            "idempotencyKey": " k ", "toAgentId": id, "phase": "draft", "instructions": "Go.",
            "case": { "create": { "caseType": "post", "title": "A" } },
            "workflow_document_text": "one, two",
        });
        let with = |changes: Value| {
            let mut body = good.clone();
            for (key, value) in changes.as_object().unwrap() {
                body[key] = value.clone();
            }
            Wanted::read(&body)
        };
        let read = with(json!({})).unwrap();
        assert_eq!((read.key.as_str(), read.documents.len()), ("k", 1));
        let there = json!({ "id": id });
        let document = |key: &str| json!([{ "key": key, "title": "T", "body": "B" }]);
        let long = "x".repeat(LONGEST_DOCUMENTS);
        for bad in [
            json!({ "to": "agent" }),
            json!({ "idempotencyKey": " " }),
            json!({ "unknown": 1 }),
            json!({ "case": {} }),
            json!({ "case": { "id": id, "create": {} } }),
            json!({ "case": there }),
            json!({ "instructions": "" }),
            json!({ "phase": "" }),
            json!({ "toAgentId": null }),
            json!({ "workflow_document_text": " \n" }),
            json!({ "workflowId": id }),
            json!({ "bindIssueId": id }),
            json!({ "bindIssueId": id, "expectedIssueStatusVersion": 0,
                    "initialDocuments": document("plan") }),
            json!({ "initialDocuments": document(" Workflow ") }),
            json!({ "initialDocuments": [document("a")[0], document("A")[0]] }),
            json!({ "initialDocuments": [{ "key": "a", "title": "T", "body": long }] }),
            json!({ "expectedHandoffVersion": -1 }),
        ] {
            assert!(with(bad.clone()).is_err(), "{bad}");
        }
        let end = json!({
            "to": "done", "idempotencyKey": "k", "case": there, "instructions": "Close it.",
            "expectedHandoffVersion": 1, "expectedIssueStatusVersion": 0,
        });
        let read = Wanted::read(&end).unwrap();
        assert_eq!((read.to, read.phase.as_str()), (None, "done"));
        for (name, value) in [("toAgentId", json!(id)), ("phase", json!("draft"))] {
            let mut bad = end.clone();
            bad[name] = value;
            assert!(Wanted::read(&bad).is_err(), "{name}");
        }
        // The order of what is said is no matter, but what is said.
        let same = with(json!({ "idempotencyKey": "other" })).unwrap();
        assert_eq!(same.fingerprint(), with(json!({})).unwrap().fingerprint());
        let other = with(json!({ "phase": "review" })).unwrap();
        assert_ne!(same.fingerprint(), other.fingerprint());
    }

    #[tokio::test]
    async fn a_case_begins_with_a_task_for_its_first_agent() {
        let d = Desk::new().await;
        let mut body = d.new_case("begin");
        body["initialDocuments"] = json!([{ "key": "Brief", "title": "Brief", "body": "Short." }]);
        let got = d.hands(&d.ann, body.clone()).await;
        assert_eq!(got.0, 202, "{}", got.1);
        assert_eq!(got.1["state"], "delivered");
        assert_eq!(got.1["handoffVersion"], 1);
        assert_eq!(got.1["callerMustYield"], false);
        let store = &d.w.state.store;
        let task = store.get_issue(id_in(&got.1["taskId"])).await.unwrap();
        assert_eq!(
            (task.title.as_str(), task.status),
            ("A post", IssueStatus::Todo)
        );
        assert_eq!(task.assignee_agent_id, Some(d.next));
        let keys = "SELECT group_concat(key) FROM (SELECT key FROM issue_documents ORDER BY key)";
        assert_eq!(d.text(keys).await.as_deref(), Some("brief,workflow"));
        let said = d.text("SELECT body FROM issue_comments").await.unwrap();
        assert_eq!(said, "Handoff to draft\n\nWrite it.");
        let woken = "SELECT status || ' ' || json_extract(context_snapshot, '$.wakeReason') \
                     FROM heartbeat_runs";
        assert_eq!(d.text(woken).await.as_deref(), Some("queued case_handoff"));

        let again = d.hands(&d.ann, body.clone()).await;
        assert_eq!((again.0, &again.1["replayed"]), (200, &json!(true)));
        assert_eq!(again.1["handoffId"], got.1["handoffId"]);
        body["phase"] = json!("review");
        assert_eq!(d.hands(&d.ann, body).await.0, 409);

        let at = format!("/api/cases/{}", got.1["caseId"].as_str().unwrap());
        let case = d.asks(&d.ann, "GET", &at, json!({})).await.1;
        assert_eq!(case["workIssue"]["id"], got.1["taskId"]);
        assert_eq!(case["phase"], "draft");
        assert_eq!(case["pendingHandoff"], Value::Null);
        // One of the same type without a key is another case.
        let other = d.hands(&d.ann, d.new_case("second")).await;
        assert_eq!(other.0, 202, "{}", other.1);
        assert_ne!(other.1["caseId"], got.1["caseId"]);
    }

    #[tokio::test]
    async fn a_task_changes_hands_when_the_run_on_it_is_over() {
        let d = Desk::new().await;
        let task = d.own_task().await;
        let run = d.w.failed_run(d.w.writer, Some(task)).await;
        d.w.run(
            "UPDATE heartbeat_runs SET status = 'running', started_at = created_at WHERE id = ?",
            &[&run],
        )
        .await;
        d.w.run(
            "UPDATE issues SET checkout_run_id = ?, execution_run_id = ? WHERE id = ?",
            &[&run, &run, &task.to_string()],
        )
        .await;
        let works = Actor::Agent {
            agent_id: d.w.writer,
            company_id: d.w.company,
            responsible_user_id: crate::routes_issues::board_user_id(&d.w.ann),
            run_id: Some(run.parse().unwrap()),
            relayed_human_user_id: None,
        };
        let request = axum::http::Request::builder().body(()).unwrap();
        let (parts, ()) = request.into_parts();
        let state = &d.w.state;
        let wanted = Wanted::read(&d.around("on", task).await).unwrap();
        let asker = asker(&works, &parts).unwrap();
        let of = (d.w.company, "same");
        let done = hand_it_over(state, &works, of, wanted, asker).await;
        let (status, Json(told)) = done.unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(told["state"], "awaiting_release");
        assert_eq!(told["callerMustYield"], true);
        // It is over for that run.
        let held = state.store.get_issue(task).await.unwrap();
        let refused = task_giving::may_change(state, &works, &held).await;
        assert_eq!(refused.unwrap_err().status(), 409);
        // At no address, but for what it cost.
        let asks = async |method: Method, path: &str| {
            let run = run.parse().unwrap();
            may_ask(state, run, &method, path).await.is_ok()
        };
        let let_go = format!("/api/issues/{task}/release");
        assert!(!asks(Method::POST, &let_go).await);
        assert!(!asks(Method::PATCH, "/api/cases/SUM-C1").await);
        assert!(asks(Method::GET, "/api/cases/SUM-C1").await);
        let costs = format!("/api/companies/{}/cost-events", d.w.company);
        assert!(asks(Method::POST, &costs).await);
        // Nor does its agent begin another run there, also when this one is over.
        let more = d.w.failed_run(d.w.writer, Some(task)).await;
        d.w.run(
            "UPDATE heartbeat_runs SET status = 'queued' WHERE id = ?",
            &[&more],
        )
        .await;
        d.w.run(
            "UPDATE heartbeat_runs SET status = 'succeeded' WHERE id = ?",
            &[&run],
        )
        .await;
        let begun = state.store.claim_next_run(d.w.writer).await.unwrap();
        assert!(begun.is_none());
        assert!(!state.store.is_ready_task(task).await.unwrap());
        d.w.run("DELETE FROM heartbeat_runs WHERE id = ?", &[&more])
            .await;
        d.w.run(
            "UPDATE heartbeat_runs SET status = 'running' WHERE id = ?",
            &[&run],
        )
        .await;
        d.sees_to().await;
        assert_eq!(d.state().await, "awaiting_release");

        d.w.run("UPDATE heartbeat_runs SET status = 'succeeded'", &[])
            .await;
        // At once, though the next look would be later.
        see_to_due(state, now()).await.unwrap();
        assert_eq!(d.state().await, "delivered");
        let given = state.store.get_issue(task).await.unwrap();
        assert_eq!(given.assignee_agent_id, Some(d.next));
        assert_eq!(given.status, IssueStatus::Todo);
        assert_eq!(given.execution_run_id, None);
        let waits = "SELECT status FROM heartbeat_runs WHERE status <> 'succeeded'";
        assert_eq!(d.text(waits).await.as_deref(), Some("queued"));
    }

    #[tokio::test]
    async fn an_agent_hands_on_only_its_own_and_for_whom_it_works() {
        let d = Desk::new().await;
        let other = d.w.task("Of others", "todo", &d.w.ann, false).await;
        let body = d.around("a", other).await;
        assert_eq!(d.hands(&d.writer, body).await.0, 403);
        let task = d.own_task().await;
        let mut stale = d.around("b", task).await;
        stale["expectedIssueStatusVersion"] = json!(d.version(task).await + 1);
        assert_eq!(d.hands(&d.writer, stale).await.0, 409);
        let got = d.hands(&d.writer, d.around("c", task).await).await;
        assert_eq!(
            (got.0, &got.1["state"]),
            (202, &json!("delivered")),
            "{}",
            got.1
        );
        let text = "SELECT d.latest_body FROM issue_documents t \
                    JOIN documents d ON d.id = t.document_id WHERE t.key = 'workflow'";
        assert_eq!(d.text(text).await.as_deref(), Some("draft, then done"));
        // It belongs to somebody else since.
        let more = json!({
            "idempotencyKey": "d", "toAgentId": d.w.writer, "phase": "back",
            "case": { "id": got.1["caseId"] }, "instructions": "Back.",
            "expectedHandoffVersion": 1, "expectedIssueStatusVersion": d.version(task).await,
        });
        assert_eq!(d.hands(&d.writer, more).await.0, 403);
        let at = format!("/api/cases/{}", got.1["caseId"].as_str().unwrap());
        let close = json!({ "status": "done" });
        assert_eq!(d.asks(&d.writer, "PATCH", &at, close.clone()).await.0, 403);
        d.w.run(
            "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
            &[&d.w.writer.to_string(), &task.to_string()],
        )
        .await;
        assert_eq!(d.asks(&d.writer, "PATCH", &at, close.clone()).await.0, 422);
        assert_eq!(d.asks(&d.ann, "PATCH", &at, close).await.0, 200);
    }

    #[tokio::test]
    async fn a_case_is_done_with_its_task() {
        let d = Desk::new().await;
        let got = d.hands(&d.ann, d.new_case("begin")).await.1;
        let task = id_in(&got["taskId"]);
        let end = json!({
            "to": "done", "idempotencyKey": "end", "case": { "id": got["caseId"] },
            "instructions": "All is there.", "expectedHandoffVersion": 1,
            "expectedIssueStatusVersion": d.version(task).await,
        });
        // Its agent does that.
        assert_eq!(d.hands(&d.writer, end.clone()).await.0, 403);
        let asked = d.hands(&d.ann, end.clone()).await;
        assert_eq!(asked.0, 202, "{}", asked.1);
        assert_eq!(asked.1["state"], "awaiting_completion");
        d.sees_to().await;
        let of_case = "SELECT status FROM cases";
        assert_eq!(d.text(of_case).await.as_deref(), Some("draft"));
        // No other handoff meanwhile.
        let mut more = end;
        more["idempotencyKey"] = json!("more");
        more["expectedHandoffVersion"] = json!(2);
        assert_eq!(d.hands(&d.ann, more).await.0, 409);
        d.w.run("UPDATE issues SET status = 'done'", &[]).await;
        d.sees_to().await;
        assert_eq!(d.state().await, "completed");
        assert_eq!(d.text(of_case).await.as_deref(), Some("done"));
    }

    #[tokio::test]
    async fn a_newer_decision_ends_what_waits_and_people_can_too() {
        let d = Desk::new().await;
        let task = d.own_task().await;
        let run = d.w.failed_run(d.w.writer, Some(task)).await;
        d.w.run(
            "UPDATE heartbeat_runs SET status = 'running' WHERE id = ?",
            &[&run],
        )
        .await;
        let got = d.hands(&d.ann, d.around("a", task).await).await;
        assert_eq!(got.1["state"], "awaiting_release", "{}", got.1);
        let case = got.1["caseId"].as_str().unwrap().to_owned();
        d.w.run("UPDATE issues SET status = 'blocked'", &[]).await;
        d.sees_to().await;
        assert_eq!(d.state().await, "cancelled");

        d.w.run("UPDATE issues SET status = 'todo'", &[]).await;
        let mut body = d.around("b", task).await;
        body["case"] = json!({ "id": case });
        body["expectedHandoffVersion"] = json!(1);
        for name in ["bindIssueId", "workflow_document_text"] {
            body.as_object_mut().unwrap().remove(name);
        }
        let got = d.hands(&d.ann, body).await;
        assert_eq!(got.0, 202, "{}", got.1);
        let all = format!("/api/cases/{case}/handoffs");
        let page = d
            .asks(&d.ann, "GET", &format!("{all}?limit=1"), json!({}))
            .await;
        assert_eq!(page.0, 200, "{}", page.1);
        assert_eq!(page.1["canControl"], true);
        assert_eq!(page.1["items"][0]["toAgentName"], "Next");
        assert_eq!(page.1["items"][0]["version"], 2);
        assert!(page.1["items"][0].get("came_with").is_none());
        let next = page.1["nextCursor"].as_str().unwrap();
        let rest = d
            .asks(&d.ann, "GET", &format!("{all}?cursor={next}"), json!({}))
            .await
            .1;
        assert_eq!(rest["items"][0]["version"], 1);
        assert_eq!(rest["nextCursor"], Value::Null);
        for bad in ["limit=0", "cursor=x", "before=never"] {
            let got = d
                .asks(&d.ann, "GET", &format!("{all}?{bad}"), json!({}))
                .await;
            assert_eq!(got.0, 422, "{bad}");
        }
        let one = format!("{all}/{}", got.1["handoffId"].as_str().unwrap());
        let retried = d
            .asks(&d.ann, "POST", &format!("{one}/retry"), json!({}))
            .await;
        assert_eq!(retried.1["state"], "awaiting_release", "{}", retried.1);
        let ended = d
            .asks(&d.ann, "POST", &format!("{one}/cancel"), json!({}))
            .await;
        assert_eq!((ended.0, &ended.1["state"]), (200, &json!("cancelled")));
        let held = d.w.state.store.get_issue(task).await.unwrap();
        assert_eq!(held.assignee_agent_id, Some(d.w.writer));
    }

    #[tokio::test]
    async fn whoever_asked_has_to_be_allowed_to_also_later() {
        let d = Desk::new().await;
        let task = d.own_task().await;
        let run = d.w.failed_run(d.w.writer, Some(task)).await;
        d.w.run(
            "UPDATE heartbeat_runs SET status = 'running' WHERE id = ?",
            &[&run],
        )
        .await;
        let got = d.hands(&d.ann, d.around("a", task).await).await;
        assert_eq!(got.1["state"], "awaiting_release", "{}", got.1);
        d.w.end_runs().await;
        d.w.run("UPDATE company_memberships SET status = 'suspended'", &[])
            .await;
        d.sees_to().await;
        assert_eq!(d.state().await, "awaiting_release");
        let why = "SELECT last_error_code FROM case_handoffs";
        let why = d.text(why).await;
        assert_eq!(why.as_deref(), Some("access_or_admission_blocked"));
        let held = d.w.state.store.get_issue(task).await.unwrap();
        assert_eq!(held.assignee_agent_id, Some(d.w.writer));
        d.w.run("UPDATE company_memberships SET status = 'active'", &[])
            .await;
        let much_later = now() + time::Duration::minutes(10);
        see_to_due(&d.w.state, much_later).await.unwrap();
        assert_eq!(d.state().await, "delivered");
    }

    #[tokio::test]
    async fn agents_do_not_hand_it_to_each_other_for_ever() {
        let d = Desk::new().await;
        let task = d.own_task().await;
        for _ in 0..task_wakes::MOST_AMONG_AGENTS {
            d.w.failed_run(d.w.writer, Some(task)).await;
        }
        let later = "UPDATE heartbeat_runs SET created_at = '2999-01-01T00:00:00.000Z'";
        d.w.run(later, &[]).await;
        let body = d.around("a", task).await;
        assert_eq!(d.hands(&d.writer, body.clone()).await.0, 429);
        let held = "SELECT action FROM activity_log WHERE action = 'issue.wake_held_back'";
        assert!(d.text(held).await.is_some());
        // A person can.
        assert_eq!(d.hands(&d.ann, body).await.0, 202);
    }

    #[tokio::test]
    async fn an_agent_that_waits_for_a_paused_task_gets_its_run_after_that() {
        let d = Desk::new().await;
        let task = d.own_task().await;
        let holds = format!("/api/issues/{task}/tree-holds");
        let paused = d
            .asks(&d.ann, "POST", &holds, json!({ "mode": "pause" }))
            .await;
        assert_eq!(paused.0, 201, "{}", paused.1);
        let got = d.hands(&d.ann, d.around("a", task).await).await;
        assert_eq!(got.1["state"], "delivered", "{}", got.1);
        let hold = paused.1["hold"]["id"].as_str().unwrap();
        let go_on = format!("{holds}/{hold}/release");
        let released = d.asks(&d.ann, "POST", &go_on, json!({})).await;
        assert_eq!(released.0, 200, "{}", released.1);
        let run = d.w.state.store.claim_next_run(d.next).await.unwrap();
        assert_eq!(run.unwrap().issue_id, Some(task));
    }

    #[tokio::test]
    async fn what_waits_can_be_called_off_and_keeps_its_task() {
        let d = Desk::new().await;
        let task = d.own_task().await;
        let run = d.w.failed_run(d.w.writer, Some(task)).await;
        d.w.run(
            "UPDATE heartbeat_runs SET status = 'running' WHERE id = ?",
            &[&run],
        )
        .await;
        let got = d.hands(&d.ann, d.around("a", task).await).await;
        assert_eq!(got.1["state"], "awaiting_release", "{}", got.1);
        assert!(d.w.state.store.delete_issue(task).await.is_err());
        // Nobody can give that agent anything now.
        d.w.run(
            "UPDATE agents SET status = 'terminated' WHERE id = ?",
            &[&d.next.to_string()],
        )
        .await;
        let case = got.1["caseId"].as_str().unwrap();
        let one = got.1["handoffId"].as_str().unwrap();
        let one = format!("/api/cases/{case}/handoffs/{one}");
        let again = d
            .asks(&d.ann, "POST", &format!("{one}/retry"), json!({}))
            .await;
        assert_eq!(again.0, 422, "{}", again.1);
        let ended = d
            .asks(&d.ann, "POST", &format!("{one}/cancel"), json!({}))
            .await;
        assert_eq!((ended.0, &ended.1["state"]), (200, &json!("cancelled")));
    }

    #[tokio::test]
    async fn nothing_of_it_is_there_while_cases_are_off() {
        let d = Desk::new().await;
        let off = json!({ "enableCases": false });
        let store = &d.w.state.store;
        store.set_instance_experimental(&off).await.unwrap();
        assert_eq!(d.hands(&d.ann, d.new_case("a")).await.0, 404);
        assert_eq!(see_to_due(&d.w.state, now()).await.unwrap(), 0);
        assert!(read_time(&fmt_time(now())).is_some());
    }
}
